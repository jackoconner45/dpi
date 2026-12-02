// Turning a tool definition into the tool the runtime executes.
//
// `core/tools/tool-definition-wrapper.ts`. The original declares every built-in tool once, as a
// `ToolDefinition`, and derives the model-facing `AgentTool` from it with `wrapToolDefinition`. The
// definition holds the metadata *and* an `execute` closure; the wrapper copies the metadata across and
// delegates `execute`. That is why a tool has one description in one place rather than two.
//
// ## The one structural difference
//
// The crate's [`ToolDefinition`] carries the metadata and the renderer, and no `execute`: its
// executor belongs to whoever created the tool, because the original's `execute` is generic over the
// tool's own `Static<TParams>` and only the tool knows how to read its arguments. So this module pairs
// the two. [`ExecutableTool`] is a definition plus its `execute`, and it is what
// [`wrap_tool_definition`] returns as an [`AgentTool`]; a built-in tool's `create_*ToolDefinition`
// answers with an `ExecutableTool`, which is the same object the original's definition is.
//
// Everything else is the original's: the wrapper exposes `name`, `label`, `description`, `parameters`,
// `outputSchema`, `constrainedSampling`, `prepareArguments` and `executionMode` from the definition,
// and passes a context either from the caller or from the factory.
//
// ## Why the invocation is owned
//
// `ToolExecution` hands a call its id, arguments, signal and update callback by value. The original's
// `execute` reads them by reference and may keep the callback across an `await`; an owned invocation
// is the Rust equivalent of that, and it removes a lifetime from every tool's `execute` closure.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use dpi_agent::{AgentTool, AgentToolResult, ToolExecution, ToolExecutionMode, ToolFailure};
use dpi_ai_core::{CancelToken, ConstrainedSampling, JsonObject, JsonValue};

use crate::extensions::ExtensionToolContext;
use crate::extensions::tool_definition::ToolDefinition;
use crate::extensions::tool_definition::ToolLoadout;
use crate::typebox::to_json_schema;

/// Receives a tool's partial results, `AgentToolUpdateCallback`.
pub type OnUpdate = dyn Fn(AgentToolResult) + Send + Sync;

/// What one call hands the tool's `execute`.
pub struct ToolInvocation {
    /// The provider-assigned call id.
    pub tool_call_id: String,
    /// The validated arguments.
    pub arguments: JsonValue,
    /// Cancellation.
    pub signal: CancelToken,
    /// Reports a partial result to the UI.
    pub on_update: Option<Arc<OnUpdate>>,
    /// The session context, when the call has one.
    ///
    /// `None` is the original's `ctx` being absent: a tool created with no session (a test, or an
    /// `Agent` driven directly) has no context, and a tool that needs one must say so.
    pub context: Option<Arc<dyn ExtensionToolContext>>,
}

/// A tool's body: the closure a definition's `execute` is.
pub type ToolExecuteFn = Arc<
    dyn Fn(
            ToolInvocation,
        ) -> Pin<Box<dyn Future<Output = Result<AgentToolResult, ToolFailure>> + Send>>
        + Send
        + Sync,
>;

/// A definition's `prepareArguments`: the raw arguments, or a replacement for them.
pub type PrepareArgumentsFn = Arc<dyn Fn(&JsonObject) -> Option<JsonObject> + Send + Sync>;

/// Creates the context for one tool call, `ToolContextFactory`.
///
/// Named so a caller can build the factory from a closure without spelling the `Arc<dyn Fn>` type.
pub type ToolContextFactory =
    Arc<dyn Fn(&str, Option<&CancelToken>) -> Arc<dyn ExtensionToolContext> + Send + Sync>;

/// A [`ToolDefinition`] together with the `execute` the original keeps inside it.
///
/// This is the object a `create*ToolDefinition` returns: the definition's members, readable as
/// [`ExecutableTool::definition`], plus the body. [`ExecutableTool::into_agent_tool`] is
/// `wrapToolDefinition`.
pub struct ExecutableTool {
    /// The declaration: name, label, description, schemas and the renderer.
    pub definition: ToolDefinition,
    /// The body.
    execute: ToolExecuteFn,
    /// The argument shim applied before schema validation.
    prepare_arguments: Option<PrepareArgumentsFn>,
    /// The context factory, used when a call supplies no context.
    context_factory: Option<ToolContextFactory>,
}

impl ExecutableTool {
    /// A tool from its declaration and its body.
    #[must_use]
    pub fn new(definition: ToolDefinition, execute: ToolExecuteFn) -> Self {
        Self {
            definition,
            execute,
            prepare_arguments: None,
            context_factory: None,
        }
    }

    /// Attaches the argument shim, `prepareArguments`.
    #[must_use]
    pub fn with_prepare_arguments(mut self, prepare: PrepareArgumentsFn) -> Self {
        self.prepare_arguments = Some(prepare);
        self
    }

    /// Attaches the context factory used when a call supplies no context.
    #[must_use]
    pub fn with_context_factory(mut self, factory: ToolContextFactory) -> Self {
        self.context_factory = Some(factory);
        self
    }

    /// The definition a caller reads: name, label, description, schemas and the renderer.
    #[must_use]
    pub fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    /// Whether the tool declared a `prepareArguments` shim.
    #[must_use]
    pub fn has_prepare_arguments(&self) -> bool {
        self.prepare_arguments.is_some()
    }

    /// The tool the runtime executes, `wrapToolDefinition`.
    ///
    /// The schema is converted once, here, so `parameters()` can answer a reference: the original
    /// hands the TypeBox object straight through, and every caller of `parameters()` expects it to be
    /// the same value each time.
    #[must_use]
    pub fn into_agent_tool(self) -> Arc<dyn AgentTool> {
        let parameters = schema_object(&self.definition.parameters);
        let output_schema = self.definition.output_schema.as_ref().map(schema_object);
        Arc::new(WrappedTool {
            definition: self.definition,
            parameters,
            output_schema,
            execute: self.execute,
            prepare_arguments: self.prepare_arguments,
            context_factory: self.context_factory,
        })
    }
}

impl std::fmt::Debug for ExecutableTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExecutableTool")
            .field("definition", &self.definition)
            .finish_non_exhaustive()
    }
}

/// Wraps one definition into an `AgentTool`, `wrapToolDefinition`.
#[must_use]
pub fn wrap_tool_definition(definition: ExecutableTool) -> Arc<dyn AgentTool> {
    definition.into_agent_tool()
}

/// Wraps several definitions, `wrapToolDefinitions`.
#[must_use]
pub fn wrap_tool_definitions(
    definitions: impl IntoIterator<Item = ExecutableTool>,
) -> Vec<Arc<dyn AgentTool>> {
    definitions
        .into_iter()
        .map(ExecutableTool::into_agent_tool)
        .collect()
}

/// The session registry's definition for a built-in tool, carrying the prompt metadata the wrapper
/// declares.
///
/// `ToolDefinition::direct` synthesizes a definition for a bare `AgentTool`, which has no
/// `promptSnippet` or guidelines. A built-in tool states both, and they are exactly what the system
/// prompt's tool list and Guidelines block are built from, so passing the tool through `direct`
/// alone silently empties both sections.
#[must_use]
pub fn into_session_definition(
    definition: ExecutableTool,
) -> crate::core::agent_session::tools::ToolDefinition {
    let snippet = definition.definition.prompt_snippet.clone();
    let guidelines = definition.definition.prompt_guidelines.clone();
    let mut session =
        crate::core::agent_session::tools::ToolDefinition::direct(definition.into_agent_tool());
    session.prompt_snippet = snippet;
    session.prompt_guidelines = guidelines;
    session
}

/// Synthesizes a minimal definition from an `AgentTool`, `createToolDefinitionFromAgentTool`.
///
/// The original's version exists so a session's registry stays definition-first when a caller supplies
/// a plain `AgentTool` with no prompt metadata. The crate's registry definition
/// ([`crate::core::agent_session::tools::ToolDefinition`]) already *is* that shape - an `AgentTool`
/// plus the framing members a declaration needs - so this returns it with the defaults such a
/// synthesized definition has: `direct` exposure, no prompt snippet, no guidelines, active on
/// registration. Nothing is copied through `Schema`, because the tool already carries its own.
#[must_use]
pub fn create_tool_definition_from_agent_tool(
    tool: Arc<dyn AgentTool>,
) -> crate::core::agent_session::tools::ToolDefinition {
    crate::core::agent_session::tools::ToolDefinition::direct(tool)
}

/// The definition's `Schema` as the `JsonObject` an `AgentTool` reports.
///
/// A tool's parameters are always an object schema - the model sends named arguments - and every
/// built-in tool states one as `Schema::object`, so the conversion cannot fail for a tool this crate
/// builds. A definition that stated a non-object schema would be describing an argument list no
/// provider can send, so the empty object is the only honest answer here rather than a panic in a
/// hot path.
fn schema_object(schema: &crate::typebox::Schema) -> JsonObject {
    match to_json_schema(schema) {
        JsonValue::Object(object) => object,
        _ => JsonObject::new(),
    }
}

/// An `ExecutableTool` as the runtime sees it.
struct WrappedTool {
    definition: ToolDefinition,
    parameters: JsonObject,
    output_schema: Option<JsonObject>,
    execute: ToolExecuteFn,
    prepare_arguments: Option<PrepareArgumentsFn>,
    context_factory: Option<ToolContextFactory>,
}

#[async_trait::async_trait]
impl AgentTool for WrappedTool {
    fn name(&self) -> &str {
        &self.definition.name
    }

    fn label(&self) -> &str {
        &self.definition.label
    }

    fn description(&self) -> &str {
        &self.definition.description
    }

    fn parameters(&self) -> &JsonObject {
        &self.parameters
    }

    fn constrained_sampling(&self) -> Option<&ConstrainedSampling> {
        self.definition.constrained_sampling.as_ref()
    }

    fn output_schema(&self) -> Option<&JsonObject> {
        self.output_schema.as_ref()
    }

    fn execution_mode(&self) -> Option<ToolExecutionMode> {
        self.definition.execution_mode
    }

    fn prepare_arguments(&self, arguments: &JsonObject) -> Option<JsonObject> {
        self.prepare_arguments
            .as_ref()
            .and_then(|prepare| prepare(arguments))
    }

    async fn execute(&self, execution: ToolExecution<'_>) -> Result<AgentToolResult, ToolFailure> {
        let ToolExecution {
            tool_call_id,
            arguments,
            signal,
            on_update,
        } = execution;
        let context = self
            .context_factory
            .as_ref()
            .map(|factory| factory(tool_call_id, Some(&signal)));
        (self.execute)(ToolInvocation {
            tool_call_id: tool_call_id.to_owned(),
            arguments,
            signal,
            on_update,
            context,
        })
        .await
    }
}

/// The loadout a `prepare_loadout` hook receives, unchanged.
///
/// This exists so a caller that only wants to re-read the declared descriptions can say so without
/// naming [`ToolLoadout`]'s dyn members; the original has no such helper, and nothing in this crate
/// calls it yet.
#[must_use]
pub fn loadout_descriptions(loadout: &dyn ToolLoadout) -> Vec<(String, String)> {
    loadout
        .declared()
        .into_iter()
        .map(|tool| (tool.name().to_owned(), tool.description().to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::tool_definition::ToolExposure;
    use crate::typebox::{Schema, optional, required};

    fn echo_tool() -> ExecutableTool {
        let definition = ToolDefinition::new(
            "echo",
            "Echo the arguments back",
            Schema::object(vec![required("text", Schema::string())]),
        );
        ExecutableTool::new(
            definition,
            Arc::new(|invocation| {
                Box::pin(async move {
                    let text = invocation
                        .arguments
                        .get("text")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_owned();
                    Ok(AgentToolResult::text(text))
                })
            }),
        )
    }

    #[tokio::test]
    async fn the_wrapper_exposes_the_definition_and_delegates_execute() {
        let tool = wrap_tool_definition(echo_tool());
        assert_eq!(tool.name(), "echo");
        assert_eq!(tool.label(), "echo");
        assert_eq!(tool.description(), "Echo the arguments back");
        // The schema reaches the runtime as the JSON object TypeBox would have produced, so the
        // declaration a provider sends is the definition's own.
        assert_eq!(
            JsonValue::Object(tool.parameters().clone()).to_json_text(),
            r#"{"type":"object","required":["text"],"properties":{"text":{"type":"string"}}}"#
        );
        let result = tool
            .execute(ToolExecution {
                tool_call_id: "c1",
                arguments: JsonValue::parse(r#"{"text":"hi"}"#).expect("json"),
                signal: CancelToken::new(),
                on_update: None,
            })
            .await
            .expect("a result");
        assert_eq!(result.text_content(), "hi");
    }

    #[tokio::test]
    async fn prepare_arguments_rewrites_the_raw_arguments_before_validation() {
        let tool =
            wrap_tool_definition(echo_tool().with_prepare_arguments(Arc::new(|arguments| {
                let mut replaced = arguments.clone();
                replaced.insert("text", "prepared");
                Some(replaced)
            })));
        let prepared = tool
            .prepare_arguments(&JsonObject::new())
            .expect("a rewrite");
        assert_eq!(prepared.get("text"), Some(&JsonValue::from("prepared")));
        assert!(
            wrap_tool_definition(echo_tool())
                .prepare_arguments(&JsonObject::new())
                .is_none()
        );
    }

    #[test]
    fn an_optional_member_is_not_required_in_the_reported_schema() {
        let definition = ToolDefinition::new(
            "t",
            "d",
            Schema::object(vec![optional("limit", Schema::number())]),
        );
        let tool = wrap_tool_definition(ExecutableTool::new(
            definition,
            Arc::new(|_| Box::pin(async { Ok(AgentToolResult::default()) })),
        ));
        assert_eq!(
            JsonValue::Object(tool.parameters().clone()).to_json_text(),
            r#"{"type":"object","properties":{"limit":{"type":"number"}}}"#
        );
        assert_eq!(tool.execution_mode(), None);
    }

    #[test]
    fn a_definition_defaults_to_direct_exposure_and_activates_on_registration() {
        let definition = ToolDefinition::new("t", "d", Schema::object(Vec::new()));
        assert_eq!(definition.exposure, ToolExposure::Direct);
        assert!(definition.activates_on_registration());
    }

    #[test]
    fn a_plain_agent_tool_becomes_a_direct_registry_definition() {
        let tool = wrap_tool_definition(echo_tool());
        let definition = create_tool_definition_from_agent_tool(Arc::clone(&tool));
        assert_eq!(definition.name(), "echo");
        assert_eq!(
            definition.exposure,
            crate::core::agent_session::tools::ToolExposure::Direct
        );
        assert!(definition.prompt_snippet.is_none());
        assert!(definition.default_active);
    }
}
