// `ToolDefinition`: a tool as an extension declares it, which is a superset of what the model sees.
// `core/extensions/types.ts`'s `ToolDefinition`, and the tool types around it.
//
// The original declares a tool once, with everything a tool needs, and derives the model-facing
// `AgentTool` from it. The extra members fall into three groups, and each has its own reason to exist:
//
//   * **What the model reads beyond name/description/parameters**: `promptSnippet` (one line for the
//     system prompt's Available-tools section), `promptGuidelines` (bullets for Guidelines), and
//     `outputSchema` (the shape of `structuredContent`, so codemode receives structure instead of
//     text).
//   * **How the session routes it**: `exposure` decides whether the model is told about it, whether
//     other tools may call it, or neither; `namespace` groups it; `defaultActive` decides whether
//     registering it activates it; `prepareLoadout` rewrites what the model is told; `reachesTools`
//     says which other tools a call may reach.
//   * **How it renders**: `renderShell`, `renderCall`, `renderResult`. Those are `dpi-tui`'s and are
//     the reason the original's type reaches the TUI; see the module note on what is absent.
//
// ## What is absent, and why
//
// Three members are not here:
//
//   * `renderCall`/`renderResult` return `dpi_tui::Component`. A Rust tool that wants its own frame
//     supplies a renderer through [`ToolDefinition::renderer`] instead, a trait object, so the
//     contract does not name the TUI's component type and `core/tools` does not depend on the TUI.
//   * `prepareArguments` returns `Static<TParams>`, a TypeScript type function with no Rust
//     counterpart. [`AgentTool::prepare_arguments`] already models it as "the arguments may be
//     replaced before validation", which is the behaviour.
//   * `ToolDefinition<TParams, TDetails, TState>` is generic over three parameters that only exist to
//     make the caller's inference work. Here the schema is a runtime [`Schema`] and the details are a
//     [`JsonValue`], which is what the original's type erases to at every boundary that crosses a
//     process or a wire.
//
// ## Why `execute` takes a context
//
// The original's `execute` receives an `ExtensionToolContext`: the extension context plus
// `executeTool()`, which runs another tool through the same validation, hooks and permission checks a
// model-issued call gets. That is why the context is a separate trait rather than part of
// [`ToolDefinition`]: a tool created with no session (a test, a `Agent` used directly) gets no context,
// and the original says so.

use std::sync::Arc;

use dpi_agent::{AgentToolResult, ToolExecutionMode};
use dpi_ai_core::model::{ModelImageResizeOptions, ModelInputLimits};
use dpi_ai_core::{ConstrainedSampling, JsonObject, JsonValue, Model, ModelInputModality};

use crate::typebox::Schema;

/// How the model reaches a tool.
///
/// `Direct` and `ModelOnly` tools are activated when they are registered; the others are not. The
/// active tool set is the set declared to the model, so `Codemode`, `Deferred` and `Hidden` are
/// registered-but-undeclared until something activates them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolExposure {
    /// Declared to the model while active, and callable while active.
    #[default]
    Direct,
    /// Declared to the model while active, never callable. For orchestrating or interactive tools.
    ModelOnly,
    /// Callable whenever registered. Not declared unless explicitly activated.
    Codemode,
    /// Like `Codemode`, but codemode tools do not list it; tool search can find it.
    Deferred,
    /// Registered but unreachable. Activating it has no effect.
    Hidden,
}

impl ToolExposure {
    /// The wire spelling, which is the original's union member.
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

    /// `defaultActive`'s default: only `direct` and `model-only` are active on registration.
    ///
    /// The original states this as a comment on `defaultActive` rather than as a predicate, but the
    /// session's activation rule reads exactly this, so it is one function instead of a repeated match.
    #[must_use]
    pub fn activates_on_registration(self) -> bool {
        matches!(self, ToolExposure::Direct | ToolExposure::ModelOnly)
    }
}

/// Hints about what a tool does, with MCP's tool-annotation meaning.
///
/// They come from the tool's author and are not verified; a permission extension uses them to decide
/// which calls to confirm.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolAnnotations {
    /// The tool does not modify its environment.
    pub read_only_hint: Option<bool>,
    /// The tool may delete or overwrite data rather than only add to it.
    pub destructive_hint: Option<bool>,
    /// Repeating a call with the same arguments has no further effect.
    pub idempotent_hint: Option<bool>,
    /// The tool reaches an open world of external entities rather than a closed domain.
    pub open_world_hint: Option<bool>,
}

/// A group of related tools, such as the tools of one MCP server.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolNamespace {
    /// For example `mcp__docs`.
    pub name: String,
    /// Other names that refer to the namespace where tools look it up by name.
    pub aliases: Vec<String>,
    /// Short summary shown once with the group in model-facing tool listings.
    pub description: Option<String>,
    /// Longer usage guidance, such as MCP server instructions. Not part of tool listings.
    pub instructions: Option<String>,
}

/// What a session's tool set looks like to a tool's `prepareLoadout`.
///
/// A trait rather than a struct of lists because `getExposure`/`getNamespace`/`getPromptGuidelines`
/// are lookups against the session's own registry, and copying them into vectors per activation would
/// be work the original does not do.
pub trait ToolLoadout: Send + Sync {
    /// Tools declared to the model, in order, with their original descriptions.
    fn declared(&self) -> Vec<Arc<dyn dpi_agent::AgentTool>>;
    /// Tools callable through `executeTool()`.
    fn callable(&self) -> Vec<Arc<dyn dpi_agent::AgentTool>>;
    /// Every registered tool.
    fn registered(&self) -> Vec<Arc<dyn dpi_agent::AgentTool>>;
    /// A tool's exposure.
    fn exposure(&self, name: &str) -> ToolExposure;
    /// A tool's namespace, when it declares one.
    fn namespace(&self, name: &str) -> Option<ToolNamespace>;
    /// A tool's `prompt_guidelines`, which a hidden declaration leaves out of the system prompt.
    fn prompt_guidelines(&self, name: &str) -> Vec<String>;
}

/// What `prepareLoadout` may change about what the model sees.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolLoadoutChanges {
    /// Model-facing descriptions of declared tools, by tool name.
    pub descriptions: Vec<(String, String)>,
    /// Declared tools whose declarations requests leave out.
    ///
    /// They stay active and callable, and the transcript still declares them, so the active set
    /// survives `/tree` and resume.
    pub hidden_declarations: Vec<String>,
}

/// The model facts a tool reads from `ctx.model`.
///
/// The original hands a tool the whole `Model<any>`. A tool in this crate reads three of its
/// members: the id (the read tool records it when the image it returned cannot be sent to the
/// model), the accepted input modalities (`input.includes("image")`), and the image resize profile
/// (`inputLimits.images.resize`) that new images are processed with. Endpoint, auth, pricing and
/// sampling are the transport's, so a tool does not see them here.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolModel {
    /// The catalog id, `model.id`.
    pub id: String,
    /// The provider id, `model.provider`.
    pub provider: String,
    /// The accepted input modalities, `model.input`.
    pub input: Vec<ModelInputModality>,
    /// The provider input limits, `model.inputLimits`.
    pub input_limits: Option<ModelInputLimits>,
}

impl ToolModel {
    /// The facts a selected model carries, for a host that already has the model object.
    #[must_use]
    pub fn from_model(model: &Model) -> Self {
        Self {
            id: model.id.clone(),
            provider: model.provider.as_str().to_owned(),
            input: model.input.clone(),
            input_limits: model.input_limits.clone(),
        }
    }

    /// Whether the model accepts image input, `model.input.includes("image")`.
    ///
    /// A model that does not still receives the image block: the provider bridge substitutes its own
    /// placeholder per request, which is what keeps a stored result right after a model switch.
    #[must_use]
    pub fn accepts_image_input(&self) -> bool {
        self.input.contains(&ModelInputModality::Image)
    }

    /// The profile new images are resized to, `model.inputLimits?.images?.resize`.
    #[must_use]
    pub fn image_resize_profile(&self) -> Option<&ModelImageResizeOptions> {
        self.input_limits.as_ref()?.images.as_ref()?.resize.as_ref()
    }
}

/// The context a tool's `execute` is handed in a session.
///
/// `ExtensionToolContext` extends the extension context with `executeTool()`. The extension context is
/// [`crate::extensions::ExtensionHost`]; this adds the one member a tool needs and the host-only path
/// does not.
#[async_trait::async_trait]
pub trait ExtensionToolContext: crate::extensions::ExtensionHost {
    /// Tools `execute_tool` can call.
    fn tools(&self) -> Vec<Arc<dyn dpi_agent::AgentTool>>;

    /// The model a call runs against, `ctx.model`.
    ///
    /// Separate from [`crate::extensions::ExtensionHost::model`], which answers the provider and id a
    /// bash spawn exports as `DPI_PROVIDER`/`DPI_MODEL`: this is the model object a tool reads limits
    /// and capabilities from, and a host without a session answers `None` for both. The read tool
    /// treats `None` as the original's `ctx.model === undefined` - the fallback resize profile, and
    /// no `imageUnsupportedByModel` detail - so a host that does not implement this keeps working
    /// with the defaults.
    fn selected_model(&self) -> Option<&ToolModel> {
        None
    }

    /// Run another tool through the same validation, hooks and permission checks as a model call.
    ///
    /// Never fails for a tool failure: an unknown tool, a validation error, a blocked call and a
    /// thrown error all come back as a result with `is_error` set. That is the original's contract and
    /// it is what makes a nested call usable from an extension: the extension handles the outcome
    /// rather than a panic.
    async fn execute_tool(
        &self,
        name: &str,
        arguments: JsonValue,
        options: ExecuteToolOptions,
    ) -> AgentToolCallOutcome;
}

/// How a nested tool call runs.
#[derive(Clone, Default)]
pub struct ExecuteToolOptions {
    /// Cancellation. Defaults to the calling tool's signal, which the host supplies when this is absent.
    pub signal: Option<dpi_ai_core::CancelToken>,
    /// Receives the nested tool's partial results, in addition to `tool_execution_update` events.
    pub on_update: Option<Arc<dyn Fn(AgentToolResult) + Send + Sync>>,
}

impl std::fmt::Debug for ExecuteToolOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExecuteToolOptions")
            .field("signal", &self.signal)
            .field("on_update", &self.on_update.is_some())
            .finish()
    }
}

/// What a nested tool call returned.
#[derive(Clone, Debug)]
pub struct AgentToolCallOutcome {
    /// The tool's result.
    pub result: AgentToolResult,
    /// The id the host assigned, `<calling id>/<n>`.
    pub tool_call_id: String,
}

/// A tool's renderer: `renderCall`/`renderResult`, which the original types as `Component`-returning.
///
/// A trait object rather than two closures because the original pairs them with one `state` value that
/// is initialised by the row and shared across the call and result renders. Kept here so
/// [`ToolDefinition`] can name the slot without depending on `dpi-tui`; the interactive components
/// implement it.
pub trait ToolRenderer: Send + Sync {
    /// Renders the call, given the arguments and the row's context.
    fn render_call(
        &self,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync>;
    /// Renders the result, given the result, its options and the row's context.
    fn render_result(
        &self,
        result: &AgentToolResult,
        options: ToolRenderResultOptions,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync>;
}

/// Whether the result view is expanded, and whether the result is still streaming.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolRenderResultOptions {
    /// Whether the result view is expanded.
    pub expanded: bool,
    /// Whether this is a partial result.
    pub is_partial: bool,
}

/// What a row's renderer is told about the row it is drawing.
///
/// The original's `ToolRenderContext extends KeybindingHints`, which is the TUI's; the two members
/// that come from it (`keybindingHints`) are absent because the port's row renderer receives the
/// resolved hint text from the session instead of resolving it itself.
#[derive(Clone, Debug)]
pub struct ToolRenderContext {
    /// The current tool call arguments, shared across the call and result renders.
    pub arguments: JsonValue,
    /// The id of this execution, stable across the call and result renders.
    pub tool_call_id: String,
    /// The working directory for this execution.
    pub cwd: String,
    /// Whether the execution has started.
    pub execution_started: bool,
    /// Whether the call's arguments are complete.
    pub args_complete: bool,
    /// Whether the result is partial.
    pub is_partial: bool,
    /// Whether the result view is expanded.
    pub expanded: bool,
    /// Whether inline images are currently shown.
    pub show_images: bool,
    /// Whether the current result is an error.
    pub is_error: bool,
    /// How long the execution took, from the final result.
    pub duration_ms: Option<f64>,
    /// The output padding the `outputPad` setting configured.
    pub output_pad: usize,
}

/// A tool as an extension declares it.
///
/// The name, label and description are separate because the model reads `description` and a user reads
/// `label`; the original never derives one from the other.
#[derive(Clone)]
pub struct ToolDefinition {
    /// The name the model calls.
    pub name: String,
    /// A human-readable label for the UI.
    pub label: String,
    /// What the tool does, shown to the model.
    pub description: String,
    /// A one-line snippet for the system prompt's Available-tools section.
    ///
    /// A custom tool is omitted from that section when this is absent.
    pub prompt_snippet: Option<String>,
    /// Bullets appended to the system prompt's Guidelines section while this tool is active.
    pub prompt_guidelines: Vec<String>,
    /// JSON Schema of the arguments.
    pub parameters: Schema,
    /// A provider-side constrained-sampling request, or `None` for "not constrained".
    ///
    /// The original's type is `false | ConstrainedSamplingConfig | undefined`, where `false` and an
    /// absent field mean the same thing; [`ConstrainedSampling`] already collapses them.
    pub constrained_sampling: Option<ConstrainedSampling>,
    /// Whether the standard colored shell frames the row, or the tool draws its own.
    pub render_shell: RenderShell,
    /// JSON Schema of `structuredContent` in successful results.
    pub output_schema: Option<Schema>,
    /// How the model reaches the tool.
    pub exposure: ToolExposure,
    /// The group the tool belongs to.
    pub namespace: Option<ToolNamespace>,
    /// Hints about what the tool does.
    pub annotations: ToolAnnotations,
    /// Whether registering the tool activates it. `None` means the exposure's default.
    pub default_active: Option<bool>,
    /// Per-tool execution-mode override.
    pub execution_mode: Option<ToolExecutionMode>,
    /// Rewrites what the model is told while this tool is active.
    pub prepare_loadout: Option<PrepareLoadoutFn>,
    /// Which tools a call with the given input may reach.
    pub reaches_tools: Option<ReachesToolsFn>,
    /// The tool's own renderer, when it draws its own row.
    pub renderer: Option<Arc<dyn ToolRenderer>>,
}

/// `prepareLoadout`: the model-facing rewrite a tool applies while it is active.
pub type PrepareLoadoutFn =
    Arc<dyn Fn(&dyn ToolLoadout) -> Option<ToolLoadoutChanges> + Send + Sync>;

/// `reachesTools`: which tools a call with the given input may reach.
pub type ReachesToolsFn = Arc<dyn Fn(&JsonObject) -> ToolReach + Send + Sync>;

/// Which tools a call may reach, from `reachesTools`'s `"all" | readonly string[]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolReach {
    /// Every tool.
    All,
    /// The named tools, namespaces, and any tool whose name contains one of these words.
    Words(Vec<String>),
}

/// Whether the row is framed by the standard shell or by the tool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RenderShell {
    /// `ToolExecutionComponent` draws the standard colored shell.
    #[default]
    Default,
    /// The tool renders its own framing.
    SelfRendered,
}

impl ToolDefinition {
    /// A definition for a tool that declares only what the model reads.
    ///
    /// The original has no such constructor; every built-in tool writes out its whole object. This
    /// exists so a caller's tool does not have to spell out eleven absent members, and it sets exactly
    /// the defaults the original's optional members have.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Schema,
    ) -> Self {
        let name = name.into();
        Self {
            label: name.clone(),
            name,
            description: description.into(),
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
            parameters,
            constrained_sampling: None,
            render_shell: RenderShell::Default,
            output_schema: None,
            exposure: ToolExposure::Direct,
            namespace: None,
            annotations: ToolAnnotations::default(),
            default_active: None,
            execution_mode: None,
            prepare_loadout: None,
            reaches_tools: None,
            renderer: None,
        }
    }

    /// Whether registering this tool activates it, applying `defaultActive`'s default.
    #[must_use]
    pub fn activates_on_registration(&self) -> bool {
        self.default_active
            .unwrap_or_else(|| self.exposure.activates_on_registration())
    }
}

impl std::fmt::Debug for ToolDefinition {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ToolDefinition")
            .field("name", &self.name)
            .field("label", &self.label)
            .field("exposure", &self.exposure)
            .finish_non_exhaustive()
    }
}
