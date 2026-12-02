// A tool the script can call, and the context its handler receives.
//
// The original's `CodemodeTool` is an object literal with optional fields and an `execute` that may
// be sync or async. The Rust equivalent is a trait: `execute` is always async (a sync handler simply
// returns a ready future), and the optional declaration fields are defaulted methods. A caller that
// wants the JS shape - a name, a description and a closure - uses [`tool`].
//
// `args` is whatever the script passed, after a JSON round trip: the prelude serializes the call's
// first argument (or all arguments, for a spread global) and the host parses it with `serde_json`.
// The return value must be JSON-serializable; an `Err` surfaces in the script as an `Error` with the
// same message, which is what lets a script's `try`/`catch` handle a failed nested call.

use std::future::Future;
use std::pin::Pin;

use async_trait::async_trait;
use serde_json::Value;

use crate::cancel::CancelToken;

/// Why a tool call failed. The message becomes the script's `Error.message`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolError {
    /// The message the script's `Error` carries.
    pub message: String,
}

impl ToolError {
    /// A failure with the message the script sees.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ToolError {}

impl From<std::io::Error> for ToolError {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.to_string())
    }
}

/// What a running tool is told about its call.
#[derive(Clone, Debug)]
pub struct ToolContext {
    /// Cancelled when the script finishes, the execution times out, the caller aborts, or the
    /// sandbox is closed. An unawaited call's record reads `cancelled` after this fires.
    pub signal: CancelToken,
}

/// A function the script can call.
///
/// `execute` returns `Option<Value>`: `None` is the script's `undefined`, which a call awaiting the
/// tool resolves to. That distinction matters because `undefined` and `null` are different values
/// inside the script even though both arrive as `null` in a JSON array.
///
/// Tools are exposed as `tools.<identifier>(args)` and listed in `ALL_TOOLS`; globals are exposed as
/// top-level functions and are not recorded in `result.calls`.
#[async_trait]
pub trait Tool: Send + Sync {
    /// The registered name. `tools["<name>"]` works as well as the identifier form.
    fn name(&self) -> &str;

    /// Shown as a doc comment by [`crate::render_declarations`] and listed in `ALL_TOOLS`.
    fn description(&self) -> Option<&str> {
        None
    }

    /// Schema of the single argument. `None` renders as `unknown`.
    fn input_schema(&self) -> Option<Value> {
        None
    }

    /// Schema of the resolved value. `None` renders as `unknown`.
    fn output_schema(&self) -> Option<Value> {
        None
    }

    /// Globals only: `execute` receives all call arguments as an array instead of the first one.
    fn spread(&self) -> bool {
        false
    }

    /// Globals only: a TypeScript parameter list and return type for the declarations, replacing
    /// the rendering from the schemas.
    fn signature(&self) -> Option<&str> {
        None
    }

    /// Runs the call. `args` is the script's argument after a JSON round trip.
    async fn execute(
        &self,
        args: Option<Value>,
        context: ToolContext,
    ) -> Result<Option<Value>, ToolError>;
}

type BoxFuture = Pin<Box<dyn Future<Output = Result<Option<Value>, ToolError>> + Send>>;

/// A tool built from a name and a closure, which is how a caller that has no type of its own
/// registers one.
pub struct FnTool {
    name: String,
    description: Option<String>,
    input_schema: Option<Value>,
    output_schema: Option<Value>,
    spread: bool,
    signature: Option<String>,
    handler: Box<dyn Fn(Option<Value>, ToolContext) -> BoxFuture + Send + Sync>,
}

impl std::fmt::Debug for FnTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FnTool")
            .field("name", &self.name)
            .finish()
    }
}

/// A tool from a name and an async closure.
pub fn tool<F, Fut>(name: impl Into<String>, handler: F) -> FnTool
where
    F: Fn(Option<Value>, ToolContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Option<Value>, ToolError>> + Send + 'static,
{
    FnTool {
        name: name.into(),
        description: None,
        input_schema: None,
        output_schema: None,
        spread: false,
        signature: None,
        handler: Box::new(move |args, context| Box::pin(handler(args, context))),
    }
}

impl FnTool {
    /// Sets the description the model reads.
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Sets the argument schema used for the declarations.
    pub fn input_schema(mut self, schema: Value) -> Self {
        self.input_schema = Some(schema);
        self
    }

    /// Sets the result schema used for the declarations.
    pub fn output_schema(mut self, schema: Value) -> Self {
        self.output_schema = Some(schema);
        self
    }

    /// Marks a global as receiving all arguments as an array.
    pub fn spread(mut self) -> Self {
        self.spread = true;
        self
    }

    /// Sets an explicit TypeScript signature, which replaces the schema rendering.
    pub fn signature(mut self, signature: impl Into<String>) -> Self {
        self.signature = Some(signature.into());
        self
    }
}

#[async_trait]
impl Tool for FnTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    fn input_schema(&self) -> Option<Value> {
        self.input_schema.clone()
    }

    fn output_schema(&self) -> Option<Value> {
        self.output_schema.clone()
    }

    fn spread(&self) -> bool {
        self.spread
    }

    fn signature(&self) -> Option<&str> {
        self.signature.as_deref()
    }

    async fn execute(
        &self,
        args: Option<Value>,
        context: ToolContext,
    ) -> Result<Option<Value>, ToolError> {
        (self.handler)(args, context).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn a_closure_tool_runs_with_the_parsed_argument() {
        let echo = tool("echo", |args, _| async move { Ok(args) });
        let value = echo
            .execute(
                Some(json!({"a": 1})),
                ToolContext {
                    signal: CancelToken::never(),
                },
            )
            .await
            .expect("call");
        assert_eq!(value, Some(json!({"a": 1})));
    }

    #[test]
    fn declaration_fields_default_to_the_js_defaults() {
        let echo = tool("echo", |_, _| async { Ok(None) });
        // Qualified, because `FnTool`'s builders share these names.
        assert_eq!(Tool::description(&echo), None);
        assert_eq!(Tool::input_schema(&echo), None);
        assert!(!Tool::spread(&echo));
    }
}
