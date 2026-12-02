// The tool registry: which tools exist, which of them are declared to the model, and which tools may
// call others.
//
// Three questions, three sets. The original keeps them apart because they really are different:
//
//   * **Registered** - the tool has an implementation the runtime can execute.
//   * **Active** - the tool is *declared* in the request's tool list, so the model may call it.
//   * **Callable** - a tool may reach it through `ctx.executeTool()`. That is every active `direct`
//     tool, plus every registered `codemode` or `deferred` tool whether or not it is active.
//
// So a `deferred` tool is callable but never declared (a search tool loads it), and a `hidden` tool
// is neither: it exists only as a name a `prepareLoadout` hook could hide a declaration for. Collapsing
// the three into one "enabled" flag is the bug this split prevents - a deferred tool declared by
// accident makes every request larger, and a direct tool that is declared but not callable breaks
// `executeTool` for a tool the model can see.
//
// ## The loadout, and why order is a set
//
// `_applyToolLoadout` takes names, keeps the currently active ones in their current order, and
// appends the newly active ones. Reordering the same names therefore does not change the prompt, which
// matters because the prompt is diffed: a reordering would emit a system-message patch that says
// nothing changed and costs a round trip of tokens.
//
// ## `prepareLoadout`
//
// A tool may rewrite another tool's declared description and hide declarations, which is how a search
// tool exposes a catalogue without listing it. The hook runs on every loadout change, and its failure
// is reported as an extension error rather than propagated: a decorative hook must not stop a turn.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use dpi_ai_core::{JsonObject, Tool};

use crate::mcp_servers::create_tool_name_matcher;

/// How a tool may be reached, `ToolExposure`.
///
/// The names are the original's; `ModelOnly` and `Hidden` are the two that make the registry's three
/// sets differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolExposure {
    /// Declared to the model and callable by other tools.
    Direct,
    /// Declared to the model only; not callable through `ctx.executeTool()`.
    ModelOnly,
    /// Callable by other tools only, such as a tool a search tool loads.
    Codemode,
    /// Callable by other tools only, and deferred in the sense that a search tool surfaces it.
    Deferred,
    /// Neither declared nor callable; a name a `prepareLoadout` hook may hide.
    Hidden,
}

impl ToolExposure {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ToolExposure::Direct => "direct",
            ToolExposure::ModelOnly => "model-only",
            ToolExposure::Codemode => "codemode",
            ToolExposure::Deferred => "deferred",
            ToolExposure::Hidden => "hidden",
        }
    }

    /// Reads a spelling, answering `None` for one this build does not know.
    ///
    /// A declaration read from a manifest is a trust boundary, so an unknown exposure is refused
    /// rather than folded into a default.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "direct" => ToolExposure::Direct,
            "model-only" => ToolExposure::ModelOnly,
            "codemode" => ToolExposure::Codemode,
            "deferred" => ToolExposure::Deferred,
            "hidden" => ToolExposure::Hidden,
            _ => return None,
        })
    }

    /// Whether activating the tool declares it to the model.
    #[must_use]
    pub fn is_declarable(self) -> bool {
        matches!(self, ToolExposure::Direct | ToolExposure::ModelOnly)
    }
}

/// What a tool's loadout hook asked for, `ToolLoadoutChanges`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolLoadoutChanges {
    /// Replacement declared descriptions, by tool name.
    pub descriptions: Vec<(String, String)>,
    /// Tools whose declarations requests leave out.
    pub hidden_declarations: Vec<String>,
}

/// The loadout a `prepareLoadout` hook sees, `ToolLoadout`.
///
/// Read-only answers plus the three lists, because a hook decides about tools it does not own: a
/// search tool hides its catalogue's declarations and rewrites the description of the one tool the
/// model calls.
pub struct ToolLoadout<'a> {
    /// The tools that would be declared.
    pub declared: &'a [Arc<dyn dpi_agent::AgentTool>],
    /// The tools callable through `ctx.executeTool()`.
    pub callable: &'a [Arc<dyn dpi_agent::AgentTool>],
    /// Every registered tool.
    pub registered: &'a [Arc<dyn dpi_agent::AgentTool>],
    /// How a tool may be reached.
    pub exposure: &'a dyn Fn(&str) -> ToolExposure,
    /// A tool's namespace, when it declared one.
    pub namespace: &'a dyn Fn(&str) -> Option<String>,
    /// A tool's prompt guidelines.
    pub prompt_guidelines: &'a dyn Fn(&str) -> Vec<String>,
}

/// One registered tool's definition, `ToolDefinition` minus its render members.
///
/// The render members (`renderShell`, `renderCall`, `renderResult`) are the TUI's and are excluded with
/// the rest of `dpi-tui`; everything a *request* carries is here.
#[derive(Clone)]
pub struct ToolDefinition {
    /// The executable tool.
    pub tool: Arc<dyn dpi_agent::AgentTool>,
    /// How it may be reached.
    pub exposure: ToolExposure,
    /// The namespace its name is grouped under, when it declared one.
    pub namespace: Option<String>,
    /// A one-line description for the system prompt's tool list, when it declared one.
    pub prompt_snippet: Option<String>,
    /// Guideline bullets the prompt appends, when it declared any.
    pub prompt_guidelines: Vec<String>,
    /// Whether registering the tool activates it. Default `true`.
    pub default_active: bool,
    /// Whether the tool reaches other tools, so a UI can show it as a caller.
    pub reaches_tools: bool,
    /// Provider-side constrained sampling, as the declaration carries it.
    pub constrained_sampling: Option<dpi_ai_core::ConstrainedSampling>,
    #[allow(clippy::type_complexity)] // The signature is the original's callback shape. A type alias would hide it, not simplify it.
    /// The loadout hook, when the tool declared one.
    pub prepare_loadout: Option<Arc<dyn Fn(&ToolLoadout<'_>) -> ToolLoadoutChanges + Send + Sync>>,
    /// Where the tool came from, for diagnostics.
    pub source: ToolSource,
}

impl ToolDefinition {
    /// A plain `direct` tool with no prompt contribution and no hook.
    #[must_use]
    pub fn direct(tool: Arc<dyn dpi_agent::AgentTool>) -> Self {
        Self {
            tool,
            exposure: ToolExposure::Direct,
            namespace: None,
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
            default_active: true,
            reaches_tools: false,
            constrained_sampling: None,
            prepare_loadout: None,
            source: ToolSource::Builtin,
        }
    }

    /// The tool's name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.tool.name()
    }

    /// The declaration a request carries.
    #[must_use]
    pub fn declaration(&self) -> Tool {
        let mut declaration = self.tool.declaration();
        declaration.constrained_sampling = self.constrained_sampling.clone();
        declaration
    }

    /// A copy with a replaced declared description, which is what a loadout hook asks for.
    fn with_description(self, description: String) -> Self {
        let parameters: JsonObject = self.tool.parameters().clone();
        let replaced = DescriptionTool {
            name: self.tool.name().to_owned(),
            label: self.tool.label().to_owned(),
            description,
            parameters,
            tool: Arc::clone(&self.tool),
        };
        Self {
            tool: Arc::new(replaced),
            ..self
        }
    }
}

impl std::fmt::Debug for ToolDefinition {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ToolDefinition")
            .field("name", &self.name())
            .field("exposure", &self.exposure)
            .finish()
    }
}

/// Where a tool came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolSource {
    /// A built-in tool of this package.
    Builtin,
    /// A tool an extension registered.
    Extension(String),
    /// A tool the SDK or the host registered outside an extension.
    Sdk(String),
}

impl ToolSource {
    /// The one-line label a diagnostic shows, `getExtensionSourceLabel`.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            ToolSource::Builtin => "builtin".to_owned(),
            ToolSource::Extension(name) => format!("extension:{name}"),
            ToolSource::Sdk(name) => format!("sdk:{name}"),
        }
    }
}

/// A tool whose declaration text a loadout hook replaced.
///
/// A wrapper rather than a clone of the tool: the executable, its schema and its hooks stay the
/// original's, and only `description` differs. That is what makes a hook's edit cheap - no tool is
/// rebuilt, and `execute` still reaches the tool the extension registered.
struct DescriptionTool {
    name: String,
    label: String,
    description: String,
    parameters: JsonObject,
    tool: Arc<dyn dpi_agent::AgentTool>,
}

#[async_trait::async_trait]
impl dpi_agent::AgentTool for DescriptionTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> &JsonObject {
        &self.parameters
    }

    fn constrained_sampling(&self) -> Option<&dpi_ai_core::ConstrainedSampling> {
        self.tool.constrained_sampling()
    }

    fn output_schema(&self) -> Option<&JsonObject> {
        self.tool.output_schema()
    }

    fn replay(&self) -> Option<dpi_agent::ReplayPolicy> {
        self.tool.replay()
    }

    fn execution_mode(&self) -> Option<dpi_agent::ToolExecutionMode> {
        self.tool.execution_mode()
    }

    fn prepare_arguments(&self, arguments: &JsonObject) -> Option<JsonObject> {
        self.tool.prepare_arguments(arguments)
    }

    async fn execute(
        &self,
        execution: dpi_agent::ToolExecution<'_>,
    ) -> Result<dpi_agent::AgentToolResult, dpi_agent::ToolFailure> {
        self.tool.execute(execution).await
    }
}

/// Applies `+name`/`-name` entries to a tool list, `applyToolModifiers`.
///
/// Entries are applied in order, so `+x` then `-x` removes `x`. A `-name` that is not present is
/// ignored, and a `+name` that is already present keeps its position, which is the rule that keeps the
/// transcript's loadout stable across a reload.
#[must_use]
pub fn apply_tool_modifiers(names: &[String], modifiers: &[String]) -> Vec<String> {
    let mut out: Vec<String> = names.to_vec();
    for modifier in modifiers {
        let (add, name) = match modifier.split_at_checked(1) {
            Some(("+", name)) => (true, name),
            Some(("-", name)) => (false, name),
            // An entry with no sign is a plain name, which the original treats as an addition.
            _ => (true, modifier.as_str()),
        };
        if name.is_empty() {
            continue;
        }
        let present = out.iter().any(|entry| entry == name);
        match (add, present) {
            (true, false) => out.push(name.to_owned()),
            (false, true) => out.retain(|entry| entry != name),
            _ => {}
        }
    }
    out
}

/// Why a loadout hook failed, reported rather than propagated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadoutHookError {
    /// The tool whose hook failed.
    pub tool: String,
    /// Where it came from.
    pub source: String,
    /// The failure's message.
    pub message: String,
}

/// The registry: every tool the session knows, in registration order.
///
/// Registration order is the order tools were added, which is the order a loadout that adds tools
/// without reordering keeps. A built-in replaces an extension tool of the same name and keeps its
/// position, as `Map.set` does, so a shadowed tool keeps the slot the model last saw it in.
#[derive(Default)]
pub struct ToolRegistry {
    definitions: Vec<ToolDefinition>,
    /// The names the model is currently told about, in the order the prompt lists them.
    active: Vec<String>,
    /// Declarations a `prepareLoadout` hook hid from requests.
    hidden_declarations: BTreeSet<String>,
}

impl ToolRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Every definition, in registration order.
    #[must_use]
    pub fn definitions(&self) -> &[ToolDefinition] {
        &self.definitions
    }

    /// One definition by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&ToolDefinition> {
        self.definitions.iter().find(|entry| entry.name() == name)
    }

    /// Whether a tool of this name is registered.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// The names currently declared to the model, in prompt order.
    #[must_use]
    pub fn active_names(&self) -> &[String] {
        &self.active
    }

    /// The declarations a hook hid from requests.
    #[must_use]
    pub fn hidden_declarations(&self) -> &BTreeSet<String> {
        &self.hidden_declarations
    }

    /// How a tool may be reached. An unregistered name is `direct`, which is the original's default
    /// for a name it has no definition for.
    #[must_use]
    pub fn exposure(&self, name: &str) -> ToolExposure {
        self.get(name)
            .map_or(ToolExposure::Direct, |entry| entry.exposure)
    }

    /// Adds or replaces one definition in place, `Map.set`'s semantics.
    ///
    /// A replacement keeps the slot the model last saw the tool in, and the active set is left alone -
    /// unlike [`Self::replace_definitions`], which prunes names the caller did not re-list. That is
    /// what a live registration needs: an MCP server connecting mid-session adds its tools without
    /// disturbing the ones already declared.
    ///
    /// Returns whether the name was new.
    pub fn upsert_definition(&mut self, definition: ToolDefinition) -> bool {
        let name = definition.name().to_owned();
        match self
            .definitions
            .iter_mut()
            .find(|entry| entry.name() == name)
        {
            Some(slot) => {
                *slot = definition;
                false
            }
            None => {
                self.definitions.push(definition);
                true
            }
        }
    }

    /// Replaces the definition set, keeping the active set as given.
    ///
    /// Used by a refresh that rebuilt the definitions from extensions and the SDK; the active names
    /// are decided by the caller because the reason it rebuilt (a loadout flag, a renewal, a restore)
    /// changes which names stay active.
    pub fn replace_definitions(&mut self, definitions: Vec<ToolDefinition>) {
        self.definitions = definitions;
        let names: std::collections::BTreeSet<String> = self
            .definitions
            .iter()
            .map(|entry| entry.name().to_owned())
            .collect();
        self.active.retain(|name| names.contains(name));
    }

    /// The tools that may be declared, given the two filters.
    ///
    /// `allowed` is the `--tools` matcher and `excluded` the `--exclude-tools` one. An MCP tool the
    /// allowlist keeps without matching it stays registered but is not declarable: it is there for
    /// codemode and tool_search, which are the only paths that may name it.
    fn is_activatable(
        &self,
        name: &str,
        allowed: Option<&(dyn Fn(&str) -> bool + Send + Sync)>,
        allowlist_filters_mcp: bool,
    ) -> bool {
        let Some(allowed) = allowed else {
            return true;
        };
        if allowed(name) || !crate::mcp_servers::is_mcp_tool_name(name) {
            return true;
        }
        // The allowlist does not name an MCP tool. It may only be declared when tool_search can load
        // it, because otherwise the model would see a tool it cannot call and no way to discover it.
        let _ = allowlist_filters_mcp;
        self.exposure(name) != ToolExposure::Direct && self.contains("tool_search")
    }

    /// Applies a loadout: which names should be active, and the filters that gate them.
    ///
    /// Returns the declared tools. The active names keep their order and newly active ones are
    /// appended, so reordering a request does not change the prompt. A tool whose declaration a hook
    /// hid stays active - it is callable and it may be named by another tool - but its declaration is
    /// filtered from requests by [`ToolRegistry::hidden_declarations`].
    pub fn apply_loadout(
        &mut self,
        requested: &[String],
        filters: &ToolFilters,
    ) -> Vec<Arc<dyn dpi_agent::AgentTool>> {
        let wanted: HashSet<&str> = requested.iter().map(String::as_str).collect();
        let mut names: Vec<String> = self
            .active
            .iter()
            .filter(|name| wanted.contains(name.as_str()))
            .cloned()
            .collect();
        for name in requested {
            if !names.iter().any(|active| active == name) {
                names.push(name.clone());
            }
        }

        let mut declared: Vec<Arc<dyn dpi_agent::AgentTool>> = Vec::new();
        self.active.clear();
        for name in names {
            let Some(entry) = self.get(&name) else {
                // An unknown name is ignored rather than refused: a restored loadout names an MCP tool
                // whose server has not connected yet, which is normal and not an error.
                continue;
            };
            if entry.exposure == ToolExposure::Hidden
                || !filters.allows(&name)
                || !self.is_activatable(
                    &name,
                    filters.allowed.as_deref(),
                    filters.allowlist_filters_mcp,
                )
            {
                continue;
            }
            declared.push(Arc::clone(&entry.tool));
            self.active.push(name);
        }

        // The hooks run after the declared set is known, because a hook reads it.
        let hook_names: Vec<String> = declared
            .iter()
            .map(|tool| tool.name().to_owned())
            .filter(|name| {
                self.get(name)
                    .is_some_and(|entry| entry.prepare_loadout.is_some())
            })
            .collect();
        self.hidden_declarations.clear();
        if hook_names.is_empty() {
            return declared;
        }
        let callable = self.callable(&ToolFilters::default());
        let registered: Vec<Arc<dyn dpi_agent::AgentTool>> = self
            .definitions
            .iter()
            .map(|entry| Arc::clone(&entry.tool))
            .collect();
        let mut descriptions: Vec<(String, String)> = Vec::new();
        for name in &hook_names {
            let Some(entry) = self.get(name) else {
                continue;
            };
            let Some(hook) = entry.prepare_loadout.clone() else {
                continue;
            };
            let exposure = |name: &str| self.exposure(name);
            let namespace = |name: &str| self.get(name).and_then(|entry| entry.namespace.clone());
            let guidelines = |name: &str| {
                self.get(name)
                    .map(|entry| entry.prompt_guidelines.clone())
                    .unwrap_or_default()
            };
            let loadout = ToolLoadout {
                declared: &declared,
                callable: &callable,
                registered: &registered,
                exposure: &exposure,
                namespace: &namespace,
                prompt_guidelines: &guidelines,
            };
            let changes = hook(&loadout);
            for (tool, description) in changes.descriptions {
                descriptions.push((tool, description));
            }
            for hidden in changes.hidden_declarations {
                self.hidden_declarations.insert(hidden);
            }
        }

        if descriptions.is_empty() {
            return declared;
        }
        declared
            .into_iter()
            .map(|tool| {
                let name = tool.name().to_owned();
                match descriptions
                    .iter()
                    .find(|(tool, _)| *tool == name)
                    .map(|(_, description)| description.clone())
                {
                    Some(description) => {
                        let definition = self
                            .get(&name)
                            .cloned()
                            .unwrap_or_else(|| ToolDefinition::direct(Arc::clone(&tool)));
                        Arc::new(ClonedTool(definition.with_description(description)))
                    }
                    None => tool,
                }
            })
            .collect()
    }

    /// The tools a tool may reach through `ctx.executeTool()`, `_getCallableTools`.
    ///
    /// Every registered `codemode` or `deferred` tool, plus the active `direct` ones. A tool whose
    /// exposure is `model_only` or `hidden` is never callable, which is what makes the exposure a
    /// decision rather than a hint.
    #[must_use]
    pub fn callable(&self, filters: &ToolFilters) -> Vec<Arc<dyn dpi_agent::AgentTool>> {
        self.definitions
            .iter()
            .filter(|entry| filters.allows(entry.name()))
            .filter(|entry| match entry.exposure {
                ToolExposure::Codemode | ToolExposure::Deferred => true,
                ToolExposure::Direct => self.active.iter().any(|name| name == entry.name()),
                ToolExposure::ModelOnly | ToolExposure::Hidden => false,
            })
            .map(|entry| Arc::clone(&entry.tool))
            .collect()
    }

    /// The tools that activating `name` would declare, which is what a registration decides.
    #[must_use]
    pub fn activates_on_registration(&self, name: &str) -> bool {
        self.get(name)
            .is_some_and(|entry| entry.exposure.is_declarable() && entry.default_active)
    }

    /// The names whose registration activates them, in registration order.
    #[must_use]
    pub fn activated_on_registration(&self) -> Vec<String> {
        self.definitions
            .iter()
            .filter(|entry| entry.exposure.is_declarable() && entry.default_active)
            .map(|entry| entry.name().to_owned())
            .collect()
    }

    /// The prompt snippets the system prompt lists, in registration order.
    ///
    /// A tool without a snippet is not listed, which is how a `hidden` or a namespace-internal tool
    /// stays out of the prompt's tool section while remaining registered.
    #[must_use]
    pub fn prompt_snippets(&self) -> Vec<(String, String)> {
        self.definitions
            .iter()
            .filter_map(|entry| {
                let snippet = normalize_prompt_snippet(entry.prompt_snippet.as_deref())?;
                Some((entry.name().to_owned(), snippet))
            })
            .collect()
    }

    /// The prompt guidelines, deduplicated, in registration order.
    #[must_use]
    pub fn prompt_guidelines(&self) -> Vec<(String, Vec<String>)> {
        self.definitions
            .iter()
            .filter_map(|entry| {
                let guidelines = normalize_prompt_guidelines(&entry.prompt_guidelines);
                (!guidelines.is_empty()).then(|| (entry.name().to_owned(), guidelines))
            })
            .collect()
    }
}

/// A clone of a definition's tool, so a described wrapper can be handed out by value.
struct ClonedTool(ToolDefinition);

#[async_trait::async_trait]
impl dpi_agent::AgentTool for ClonedTool {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn label(&self) -> &str {
        self.0.tool.label()
    }

    fn description(&self) -> &str {
        self.0.tool.description()
    }

    fn parameters(&self) -> &JsonObject {
        self.0.tool.parameters()
    }

    fn constrained_sampling(&self) -> Option<&dpi_ai_core::ConstrainedSampling> {
        self.0.tool.constrained_sampling()
    }

    fn output_schema(&self) -> Option<&JsonObject> {
        self.0.tool.output_schema()
    }

    fn replay(&self) -> Option<dpi_agent::ReplayPolicy> {
        self.0.tool.replay()
    }

    fn execution_mode(&self) -> Option<dpi_agent::ToolExecutionMode> {
        self.0.tool.execution_mode()
    }

    fn prepare_arguments(&self, arguments: &JsonObject) -> Option<JsonObject> {
        self.0.tool.prepare_arguments(arguments)
    }

    async fn execute(
        &self,
        execution: dpi_agent::ToolExecution<'_>,
    ) -> Result<dpi_agent::AgentToolResult, dpi_agent::ToolFailure> {
        self.0.tool.execute(execution).await
    }
}

/// The two name filters, `--tools` and `--exclude-tools`.
///
/// Structures rather than two `Option<closure>` parameters because the third answer - whether the
/// allowlist filters MCP tools - is derived from the same list, and a caller that built one without
/// the other would get a registry where an MCP tool is declared without a way to load it.
/// Answers whether a path is excluded from a tool's output, which is a caller-supplied predicate.
///
/// Named rather than inlined: the same `Arc<dyn Fn(&str) -> bool + Send + Sync>` appears on several
/// members, and an inline spelling makes each of them hard to read and easy to get subtly wrong.
pub type ExcludedPredicate = std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Default)]
pub struct ToolFilters {
    #[allow(clippy::type_complexity)]
    /// The allowlist matcher, when the flag was given.
    pub allowed: Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>,
    /// The denylist matcher, when the flag was given.
    pub excluded: Option<ExcludedPredicate>,
    /// Whether the allowlist filters MCP tools.
    ///
    /// True when the list is empty (`--no-tools`) or names an MCP tool; false keeps MCP tools
    /// registered for codemode and tool_search.
    pub allowlist_filters_mcp: bool,
}

impl std::fmt::Debug for ToolFilters {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ToolFilters")
            .field("allowed", &self.allowed.is_some())
            .field("excluded", &self.excluded.is_some())
            .field("allowlist_filters_mcp", &self.allowlist_filters_mcp)
            .finish()
    }
}

impl ToolFilters {
    /// Builds the filters from the two flag values, the original's constructor logic.
    #[must_use]
    pub fn from_flags(allowed: Option<&[String]>, excluded: Option<&[String]>) -> Self {
        let allowlist_filters_mcp = allowed.is_some_and(|list| {
            list.is_empty() || list.iter().any(|entry| entry.starts_with("mcp__"))
        });
        Self {
            allowed: allowed.map(|list| {
                let matcher = create_tool_name_matcher(list);
                Arc::new(matcher) as Arc<dyn Fn(&str) -> bool + Send + Sync>
            }),
            excluded: excluded.map(|list| {
                let matcher = create_tool_name_matcher(list);
                Arc::new(matcher) as Arc<dyn Fn(&str) -> bool + Send + Sync>
            }),
            allowlist_filters_mcp,
        }
    }

    /// Whether the tool stays registered at all.
    ///
    /// An MCP tool the allowlist does not name is kept unless the allowlist filters MCP tools, which
    /// is the case `--no-tools` and an allowlist naming an MCP tool both create.
    #[must_use]
    pub fn allows(&self, name: &str) -> bool {
        if self
            .excluded
            .as_ref()
            .is_some_and(|excluded| excluded(name))
        {
            return false;
        }
        let Some(allowed) = &self.allowed else {
            return true;
        };
        if allowed(name) {
            return true;
        }
        !self.allowlist_filters_mcp && crate::mcp_servers::is_mcp_tool_name(name)
    }
}

/// The built-in tool names a session starts with, `DEFAULT_TOOL_NAMES`.
pub const DEFAULT_TOOL_NAMES: [&str; 4] = ["read", "bash", "edit", "write"];

/// One tool's public description, `ToolInfo` minus its render members.
#[derive(Clone, Debug)]
pub struct ToolInfo {
    /// The tool's name.
    pub name: String,
    /// What it does.
    pub description: String,
    /// Its argument schema.
    pub parameters: JsonObject,
    /// The guideline bullets it contributes to the prompt.
    pub prompt_guidelines: Vec<String>,
    /// How it may be reached.
    pub exposure: ToolExposure,
    /// Its namespace, when it declared one.
    pub namespace: Option<String>,
    /// Whether it reaches other tools.
    pub reaches_tools: bool,
    /// Where it came from, as a label.
    pub source: String,
}

/// Collapses a snippet to one line, or `None` when it has no text.
///
/// A snippet is one line in the prompt's tool list, so a multi-line one is folded rather than
/// truncated: the author's whole sentence survives.
#[must_use]
pub fn normalize_prompt_snippet(text: Option<&str>) -> Option<String> {
    let text = text?;
    let one_line = text
        .split(['\r', '\n'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let collapsed = one_line.split_whitespace().collect::<Vec<_>>().join(" ");
    (!collapsed.is_empty()).then_some(collapsed)
}

/// Trims, drops empties and de-duplicates guidelines, keeping first-seen order.
#[must_use]
pub fn normalize_prompt_guidelines(guidelines: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    guidelines
        .iter()
        .map(|guideline| guideline.trim())
        .filter(|guideline| !guideline.is_empty())
        .filter(|guideline| seen.insert((*guideline).to_owned()))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifiers_apply_in_order() {
        let names = vec!["a".to_owned(), "b".to_owned()];
        assert_eq!(
            apply_tool_modifiers(&names, &["-a".to_owned(), "+c".to_owned()]),
            vec!["b".to_owned(), "c".to_owned()]
        );
        // `+` then `-` removes; `-` then `+` re-adds at the end.
        assert_eq!(
            apply_tool_modifiers(&names, &["+a".to_owned(), "-a".to_owned()]),
            vec!["b".to_owned()]
        );
        assert_eq!(
            apply_tool_modifiers(&names, &["-a".to_owned(), "+a".to_owned()]),
            vec!["b".to_owned(), "a".to_owned()]
        );
    }

    #[test]
    fn a_plain_entry_adds() {
        assert_eq!(
            apply_tool_modifiers(&[], &["search".to_owned()]),
            vec!["search".to_owned()]
        );
    }

    #[test]
    fn a_snippet_is_folded_to_one_line() {
        assert_eq!(
            normalize_prompt_snippet(Some("  read a file\n  with a path ")),
            Some("read a file with a path".to_owned())
        );
        assert_eq!(normalize_prompt_snippet(Some("   \n ")), None);
        assert_eq!(normalize_prompt_snippet(None), None);
    }

    #[test]
    fn guidelines_are_trimmed_and_deduplicated() {
        let guidelines = vec![
            " a ".to_owned(),
            "b".to_owned(),
            "a".to_owned(),
            "  ".to_owned(),
        ];
        assert_eq!(
            normalize_prompt_guidelines(&guidelines),
            vec!["a".to_owned(), "b".to_owned()]
        );
    }

    #[test]
    fn a_denylist_removes_and_an_allowlist_keeps_mcp_unless_it_filters() {
        let excluded = vec!["grep".to_owned()];
        let filters = ToolFilters::from_flags(None, Some(&excluded));
        assert!(!filters.allows("grep"));
        assert!(filters.allows("read"));

        let empty: Vec<String> = Vec::new();
        let filters = ToolFilters::from_flags(Some(&empty), None);
        assert!(!filters.allows("read"));
        assert!(!filters.allows("mcp__server__tool"));

        let named = vec!["read".to_owned()];
        let filters = ToolFilters::from_flags(Some(&named), None);
        assert!(filters.allows("read"));
        // An MCP tool the allowlist does not name stays registered for codemode and tool_search.
        assert!(filters.allows("mcp__server__tool"));

        let naming_mcp = vec!["mcp__server__tool".to_owned()];
        let filters = ToolFilters::from_flags(Some(&naming_mcp), None);
        assert!(!filters.allows("read"));
        assert!(filters.allows("mcp__server__tool"));
    }
}
