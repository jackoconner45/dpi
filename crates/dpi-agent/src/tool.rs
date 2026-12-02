// The tool a run can execute, and the results it returns.
//
// `AgentTool` is the original's `Tool` plus the runtime members: a `label` for the UI, an optional
// argument shim, an output schema, a replay policy, an execution mode, and `execute`. In
// TypeScript it is an object literal whose `execute` may be sync or async and whose optional
// members may be undefined; here it is a trait whose optional members are defaulted methods, with
// [`ToolFn`] as the closure-based form for a caller that has no type of its own.
//
// `execute` returns `Result<AgentToolResult, ToolFailure>` rather than throwing. The original
// catches a thrown value and turns `error.message` (or `String(error)`) into an error result, so
// the message carried by [`ToolFailure`] is what the model reads back.

use std::future::Future;
use std::pin::Pin;

use async_trait::async_trait;
use dpi_ai_core::{Extra, JsonObject, JsonValue, Tool, ToolReference, Usage};

use crate::cancel::CancelToken;

/// Why a tool failed, as the model will read it.
///
/// The original reports `error instanceof Error ? error.message : String(error)`; this is that
/// string. Keeping it a type rather than `String` makes the `ToolFailure` case impossible to confuse
/// with a successful result whose content happens to say something went wrong.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolFailure {
    /// The message that becomes the tool result's text.
    pub message: String,
}

impl ToolFailure {
    /// A failure with the message the model reads.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ToolFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ToolFailure {}

/// What a tool returns: the content the model sees, and details for the UI.
///
/// Member order matches the original's object literal so a serialised result matches what
/// `JSON.stringify` would have produced. `details` is `Option<JsonValue>` because the original types
/// it `T = JsonValue | undefined`: absent, `null` and a value are three different states, and a tool
/// that returns `details: null` means the middle one.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolResult {
    /// Text or image content returned to the model.
    pub content: Vec<dpi_ai_core::content::UserContentBlock>,
    /// Arbitrary structured details for logs or UI rendering. Not sent to the model.
    #[serde(
        default,
        with = "dpi_ai_core::json::optional_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub details: Option<JsonValue>,
    /// Machine-readable result matching the tool's `outputSchema`.
    #[serde(
        default,
        with = "dpi_ai_core::json::optional_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub structured_content: Option<JsonValue>,
    /// Usage from the final tool execution itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Report a failure without throwing; the model sees `content` as an error result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    /// Hint that the agent should stop after the current tool batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminate: Option<bool>,
}

impl AgentToolResult {
    /// A result with text content and no details, the shape most tools return.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![dpi_ai_core::TextContent::new(text).into()],
            ..Self::default()
        }
    }

    /// The concatenated text blocks, which is what a test compares.
    ///
    /// `content_text` takes the LLM-facing `ContentBlock` union; this one holds the same two block
    /// types, so the text is collected directly rather than converted.
    #[must_use]
    pub fn text_content(&self) -> String {
        let mut text = String::new();
        for block in &self.content {
            if let dpi_ai_core::content::UserContentBlock::Text(content) = block {
                text.push_str(&content.text);
            }
        }
        text
    }
}

/// How a batch of tool calls from one assistant message is executed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolExecutionMode {
    /// Prepare, execute and finalize each call before the next one starts.
    Sequential,
    /// Prepare calls in order, then let the prepared ones run concurrently.
    #[default]
    Parallel,
}

/// A tool's recovery policy for an effect whose durable intent exists but whose outcome is unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplayPolicy {
    /// The effect must never be replayed.
    Never,
    /// Replaying the effect is safe.
    Safe,
}

/// What a running tool is told about its call.
pub struct ToolExecution<'a> {
    /// The provider-assigned call id, echoed back on the result message.
    pub tool_call_id: &'a str,
    /// The validated arguments.
    ///
    /// The validated value, not the raw one: the original passes `validateToolArguments`'s coerced
    /// output, so a schema that declares a number receives a number even when the model sent `"42"`.
    pub arguments: JsonValue,
    /// Cancellation, which a long-running tool should poll.
    pub signal: CancelToken,
    /// Reports a partial result to the UI.
    ///
    /// Owned rather than borrowed so a tool may keep it across an await; the original scopes it to one
    /// `execute()` call and ignores updates after it settles, and the loop's sink checks the same flag,
    /// so a call that stashes the callback and fires it later is dropped.
    pub on_update: Option<std::sync::Arc<dyn Fn(AgentToolResult) + Send + Sync>>,
}

/// A tool the agent runtime can execute.
///
/// Every method takes `&self` because a run shares its tool set across concurrently executing calls;
/// a tool that needs to mutate its own state uses interior mutability, as the original's closure
/// would capture mutable variables.
#[async_trait]
pub trait AgentTool: Send + Sync {
    /// The name the model calls.
    fn name(&self) -> &str;

    /// A human-readable label for UI display. The original requires it; it defaults to the name.
    fn label(&self) -> &str {
        self.name()
    }

    /// What the tool does, shown to the model.
    fn description(&self) -> &str;

    /// JSON Schema of the arguments.
    fn parameters(&self) -> &JsonObject;

    /// Provider-side constrained sampling, when the tool declares it.
    fn constrained_sampling(&self) -> Option<&dpi_ai_core::ConstrainedSampling> {
        None
    }

    /// JSON Schema of `structuredContent` in successful results.
    fn output_schema(&self) -> Option<&JsonObject> {
        None
    }

    /// Recovery policy for a durable effect.
    fn replay(&self) -> Option<ReplayPolicy> {
        None
    }

    /// Per-tool override of the batch's execution mode.
    fn execution_mode(&self) -> Option<ToolExecutionMode> {
        None
    }

    /// A compatibility shim for raw tool-call arguments, applied before schema validation.
    ///
    /// The original returns the same object to mean "unchanged" and can return `args` unchanged by
    /// identity; `None` is that case here, and `Some` is a replaced argument object.
    fn prepare_arguments(&self, _arguments: &JsonObject) -> Option<JsonObject> {
        None
    }

    /// Runs the call.
    async fn execute(&self, execution: ToolExecution<'_>) -> Result<AgentToolResult, ToolFailure>;

    /// The declaration the transcript records and the model is told about.
    ///
    /// `toToolDeclaration` drops the runtime members, so two tools differing only in
    /// `executionMode` declare the same interface and produce no tool-change message.
    fn declaration(&self) -> Tool {
        Tool {
            name: self.name().to_string(),
            description: self.description().to_string(),
            parameters: self.parameters().clone(),
            constrained_sampling: self.constrained_sampling().cloned(),
            extra: Extra::new(),
        }
    }
}

impl std::fmt::Debug for dyn AgentTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentTool")
            .field("name", &self.name())
            .finish()
    }
}

type BoxToolFuture<'a> =
    Pin<Box<dyn Future<Output = Result<AgentToolResult, ToolFailure>> + Send + 'a>>;

/// A closure tool's argument preparation, which may rewrite the parsed arguments before validation.
type PrepareArgumentsFn = Box<dyn Fn(&JsonObject) -> Option<JsonObject> + Send + Sync>;

/// A closure tool's body.
type ToolHandlerFn = Box<dyn Fn(ToolInvocation) -> BoxToolFuture<'static> + Send + Sync>;

/// A tool built from a name and a closure, the form a caller with no type of its own uses.
pub struct ToolFn {
    name: String,
    label: Option<String>,
    description: String,
    parameters: JsonObject,
    constrained_sampling: Option<dpi_ai_core::ConstrainedSampling>,
    output_schema: Option<JsonObject>,
    replay: Option<ReplayPolicy>,
    execution_mode: Option<ToolExecutionMode>,
    prepare: Option<PrepareArgumentsFn>,
    handler: ToolHandlerFn,
}

/// The owned inputs a closure tool's handler receives.
///
/// A separate struct from [`ToolExecution`] because the closure's future is boxed with a `'static`
/// bound in practice: the handler is called with owned values and an owned update sink, so it can
/// hold them across an await.
pub struct ToolInvocation {
    /// The provider-assigned call id.
    pub tool_call_id: String,
    /// The validated arguments.
    pub arguments: JsonValue,
    /// Cancellation, which a long-running tool should poll.
    pub signal: CancelToken,
    /// Reports a partial result to the UI.
    pub on_update: Option<std::sync::Arc<dyn Fn(AgentToolResult) + Send + Sync>>,
}

impl std::fmt::Debug for ToolFn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ToolFn")
            .field("name", &self.name)
            .finish()
    }
}

/// A tool from a name and a handler.
pub fn tool_fn<F, Fut>(name: impl Into<String>, handler: F) -> ToolFn
where
    F: Fn(ToolInvocation) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<AgentToolResult, ToolFailure>> + Send + 'static,
{
    ToolFn {
        name: name.into(),
        label: None,
        description: String::new(),
        parameters: JsonObject::new(),
        constrained_sampling: None,
        output_schema: None,
        replay: None,
        execution_mode: None,
        prepare: None,
        handler: Box::new(move |invocation| Box::pin(handler(invocation))),
    }
}

impl ToolFn {
    /// Sets the UI label, which [`AgentTool::label`] reads.
    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Sets the description the model reads.
    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// Sets the argument schema.
    #[must_use]
    pub fn parameters(mut self, parameters: JsonObject) -> Self {
        self.parameters = parameters;
        self
    }

    /// Sets the argument shim applied before validation.
    #[must_use]
    pub fn prepare_arguments(
        mut self,
        prepare: impl Fn(&JsonObject) -> Option<JsonObject> + Send + Sync + 'static,
    ) -> Self {
        self.prepare = Some(Box::new(prepare));
        self
    }

    /// Sets the output schema.
    #[must_use]
    pub fn output_schema(mut self, schema: JsonObject) -> Self {
        self.output_schema = Some(schema);
        self
    }

    /// Sets the per-tool execution mode.
    #[must_use]
    pub fn execution_mode(mut self, mode: ToolExecutionMode) -> Self {
        self.execution_mode = Some(mode);
        self
    }

    /// Sets the replay policy.
    #[must_use]
    pub fn replay(mut self, replay: ReplayPolicy) -> Self {
        self.replay = Some(replay);
        self
    }

    /// Sets provider-side constrained sampling.
    #[must_use]
    pub fn constrained_sampling(mut self, sampling: dpi_ai_core::ConstrainedSampling) -> Self {
        self.constrained_sampling = Some(sampling);
        self
    }
}

#[async_trait]
impl AgentTool for ToolFn {
    fn name(&self) -> &str {
        &self.name
    }

    fn label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.name)
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> &JsonObject {
        &self.parameters
    }

    fn constrained_sampling(&self) -> Option<&dpi_ai_core::ConstrainedSampling> {
        self.constrained_sampling.as_ref()
    }

    fn output_schema(&self) -> Option<&JsonObject> {
        self.output_schema.as_ref()
    }

    fn replay(&self) -> Option<ReplayPolicy> {
        self.replay
    }

    fn execution_mode(&self) -> Option<ToolExecutionMode> {
        self.execution_mode
    }

    fn prepare_arguments(&self, arguments: &JsonObject) -> Option<JsonObject> {
        self.prepare.as_ref().and_then(|prepare| prepare(arguments))
    }

    async fn execute(&self, execution: ToolExecution<'_>) -> Result<AgentToolResult, ToolFailure> {
        (self.handler)(ToolInvocation {
            tool_call_id: execution.tool_call_id.to_string(),
            arguments: execution.arguments,
            signal: execution.signal,
            on_update: execution.on_update,
        })
        .await
    }
}

/// A tool removed from the set, as the transcript records it.
#[must_use]
pub fn tool_reference(name: &str) -> ToolReference {
    ToolReference {
        name: name.to_string(),
        extra: Extra::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_result_omits_absent_members_and_writes_details_as_an_object() {
        let result = AgentToolResult {
            content: vec![dpi_ai_core::TextContent::new("boom").into()],
            details: Some(JsonValue::Object(JsonObject::new())),
            ..AgentToolResult::default()
        };
        assert_eq!(
            serde_json::to_string(&result).unwrap(),
            r#"{"content":[{"type":"text","text":"boom"}],"details":{}}"#
        );
    }

    #[test]
    fn a_null_details_value_is_kept_apart_from_an_absent_one() {
        let nulled = AgentToolResult {
            details: Some(JsonValue::Null),
            ..AgentToolResult::default()
        };
        assert_eq!(
            serde_json::to_string(&nulled).unwrap(),
            r#"{"content":[],"details":null}"#
        );
        assert_eq!(
            serde_json::to_string(&AgentToolResult::default()).unwrap(),
            r#"{"content":[]}"#
        );
    }

    #[tokio::test]
    async fn a_closure_tool_reports_its_declaration() {
        let tool = tool_fn("echo", |invocation| async move {
            Ok(AgentToolResult::text(invocation.arguments.to_json_text()))
        })
        .description("Echo")
        .with_label("Echo");
        assert_eq!(AgentTool::name(&tool), "echo");
        assert_eq!(AgentTool::label(&tool), "Echo");
        let declaration = tool.declaration();
        assert_eq!(declaration.name, "echo");
        let result = tool
            .execute(ToolExecution {
                tool_call_id: "c1",
                arguments: JsonValue::from(7.0),
                signal: CancelToken::new(),
                on_update: None,
            })
            .await
            .expect("a result");
        assert_eq!(result.text_content(), "7");
    }
}
