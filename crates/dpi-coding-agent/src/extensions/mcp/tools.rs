// MCP tools adapted to pi tool definitions, ported from `extensions/mcp/tools.ts`.
//
// Results map onto dpi's model-facing content (text and images). Text over 20KB keeps its start and
// end with the middle cut out, and the full text is saved to a temp file the model can read. Binary
// resources other than images are saved to temp files too, and resource links name the
// `read_mcp_resource` tool. Scripts receive the whole `CallToolResult` without `_meta` (`content`
// blocks as sent by the server, `structuredContent`, `isError`), never truncated.
//
// ## Why the parameters are a raw schema
//
// The original hands `normalizeMcpInputSchema(tool.inputSchema)` to TypeBox, casting it: a TypeBox
// schema is a JSON object at runtime. An MCP server's schema can hold `$ref`, `$defs`, `anyOf` and
// vendor keywords that this crate's `typebox::Schema` AST does not model, so it travels as
// [`Schema::Unsafe`] and is emitted verbatim. The same holds for the `CallToolResult` output schema.
//
// ## What is not here
//
// `createMcpToolRenderers` draws a call and a result row out of `Text`, `Container`,
// `VisualLinePreview`, `formatToolCallWithArgs` and `keyHint`, all of which belong to the
// interactive mode (`modes/interactive/`). The renderer is registered by the host, so it is not part
// of this module; see `ui.rs` for the manager view, which is this slice's TUI work.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use dpi_agent::{AgentToolResult, ToolFailure};
use dpi_ai_core::content::{ImageContent, TextContent, UserContentBlock};
use dpi_ai_core::{JsNumber, JsonObject, JsonValue};
use dpi_mcp::output_limit::{LimitedMcpContent, McpOutputSaver, SavedData};
use dpi_mcp::protocol::content::LlmContent;
use dpi_mcp::protocol::types::{CallToolResult, ProgressNotification, Tool as McpTool};
use dpi_mcp::{McpError, McpRequestOptions};

use crate::core::tools::tool_definition_wrapper::{ExecutableTool, ToolInvocation};
use crate::extensions::mcp::config::McpExposure;
use crate::extensions::tool_definition::{
    ToolAnnotations, ToolDefinition, ToolExposure, ToolNamespace,
};
use crate::output_files::write_output_file;
use crate::typebox::Schema;

pub use crate::mcp_servers::READ_MCP_RESOURCE_TOOL;

/// Tool exposure of an MCP exposure. `codemode` and `deferred` both leave tools out of the codemode
/// description; they differ only in which tool the MCP extension activates to reach them.
#[must_use]
pub fn to_tool_exposure(exposure: McpExposure) -> ToolExposure {
    match exposure {
        McpExposure::Codemode => ToolExposure::Deferred,
        McpExposure::Deferred => ToolExposure::Deferred,
        McpExposure::Direct => ToolExposure::Direct,
        McpExposure::Hidden => ToolExposure::Hidden,
    }
}

/// The details of a converted MCP result, which `details.fullOutputPath` names the saved full text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpToolDetails {
    /// The server the tool belongs to, as configured.
    pub server: String,
    /// The tool's name in the server, not the name the model calls.
    pub tool: String,
    /// The temp file holding the full text, when the model-facing text was truncated.
    pub full_output_path: Option<String>,
}

impl McpToolDetails {
    /// The object the original builds as its `details`, key order included.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut object = JsonObject::new();
        object.insert("server", self.server.as_str());
        object.insert("tool", self.tool.as_str());
        if let Some(path) = &self.full_output_path {
            object.insert("fullOutputPath", path.as_str());
        }
        JsonValue::Object(object)
    }
}

/// Saves the full text of a truncated result, or a binary resource, to a temp file and returns its
/// path, `saveToTempFile`. The extension includes the dot, as dpi-mcp's saver contract states it.
pub fn save_to_temp_file(data: SavedData<'_>, extension: &str) -> Result<String, McpError> {
    write_output_file("dpi-mcp", extension, data.as_bytes())
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|error| McpError::Io(error.to_string()))
}

/// The default [`McpOutputSaver`]: `saveToTempFile`.
pub struct TempFileSaver;

#[async_trait]
impl McpOutputSaver for TempFileSaver {
    async fn save(&self, data: SavedData<'_>, extension: &str) -> Result<String, McpError> {
        save_to_temp_file(data, extension)
    }
}

/// The client an MCP tool calls through, `McpToolCaller`.
#[async_trait]
pub trait McpToolCaller: Send + Sync {
    /// Call one tool on the server.
    async fn call_tool(
        &self,
        name: &str,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        options: &McpRequestOptions,
    ) -> Result<CallToolResult, McpError>;
}

/// How [`convert_mcp_result`] handles what the model cannot read inline.
#[derive(Default)]
pub struct ConvertMcpResultOptions {
    /// Saves truncated text and binary resources. Default: a temp file.
    pub save_output: Option<Arc<dyn McpOutputSaver>>,
    /// Whether the server's resources can be read with `read_mcp_resource`, which resource links
    /// then name.
    pub readable_resources: bool,
}

/// Convert an MCP result. An `isError` result becomes an error result that keeps the structured
/// result.
pub async fn convert_mcp_result(
    server: &str,
    tool: &str,
    result: &CallToolResult,
    options: &ConvertMcpResultOptions,
) -> AgentToolResult {
    let default_saver = TempFileSaver;
    let save_output: &dyn McpOutputSaver = match &options.save_output {
        Some(saver) => saver.as_ref(),
        None => &default_saver,
    };
    let mut converted = dpi_mcp::to_mcp_model_content(
        server,
        &result.content,
        result.structured_content.as_ref(),
        &dpi_mcp::McpModelContentOptions {
            save_output: Some(save_output),
            read_resource_tool: options.readable_resources.then_some(READ_MCP_RESOURCE_TOOL),
        },
    )
    .await;
    if result.is_error == Some(true) && text_of(&converted).is_empty() {
        converted.push(LlmContent::text(format!(
            "MCP tool {server}/{tool} returned an error"
        )));
    }
    let LimitedMcpContent {
        content,
        full_output_path,
    } = dpi_mcp::limit_mcp_content(&converted, Some(save_output)).await;
    let details = McpToolDetails {
        server: server.to_owned(),
        tool: tool.to_owned(),
        full_output_path,
    };
    AgentToolResult {
        content: content.into_iter().map(to_user_content).collect(),
        details: Some(details.to_json()),
        structured_content: Some(script_result(result)),
        usage: None,
        is_error: (result.is_error == Some(true)).then_some(true),
        terminate: None,
    }
}

/// The converted text blocks joined, which is how the original checks for an empty error result.
fn text_of(content: &[LlmContent]) -> String {
    content
        .iter()
        .filter_map(LlmContent::as_text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The result a script receives: the server's own object without `_meta`.
fn script_result(result: &CallToolResult) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert(
        "content",
        JsonValue::Array(
            result
                .content
                .iter()
                .map(|block| block.to_value().into())
                .collect(),
        ),
    );
    if let Some(structured) = &result.structured_content {
        object.insert("structuredContent", structured.clone());
    }
    if let Some(is_error) = result.is_error {
        object.insert("isError", is_error);
    }
    for (key, value) in &result.extra {
        // Sorted by key, where the server's own order is the original's: forwarded extras are rare
        // and `_meta` is the one this drops.
        if key != "_meta" {
            object.insert(key.as_str(), value.clone());
        }
    }
    JsonValue::Object(object)
}

/// A dpi-mcp wire object as this crate's ordered JSON object.
fn wire_object(map: serde_json::Map<String, serde_json::Value>) -> JsonObject {
    let mut object = JsonObject::new();
    for (key, value) in map {
        object.insert(key, JsonValue::from(value));
    }
    object
}

/// One block of model content as the agent's result content.
fn to_user_content(content: LlmContent) -> UserContentBlock {
    match content {
        LlmContent::Text { text } => TextContent::new(text).into(),
        LlmContent::Image { data, mime_type } => ImageContent::new(data, mime_type).into(),
    }
}

/// The boolean hints of an MCP tool's annotations, or `None` when it has none.
///
/// Each hint is read on its own, as the original's `typeof value === "boolean"` check does: a server
/// that sends `"destructiveHint": "sometimes"` loses only that hint, not the whole annotation object.
#[must_use]
pub fn to_tool_annotations(tool: &McpTool) -> Option<ToolAnnotations> {
    let value = tool.to_value();
    let annotations = value.get("annotations")?.as_object()?;
    let hint = |name: &str| annotations.get(name).and_then(serde_json::Value::as_bool);
    let hints = ToolAnnotations {
        read_only_hint: hint("readOnlyHint"),
        destructive_hint: hint("destructiveHint"),
        idempotent_hint: hint("idempotentHint"),
        open_world_hint: hint("openWorldHint"),
    };
    let any = hints.read_only_hint.is_some()
        || hints.destructive_hint.is_some()
        || hints.idempotent_hint.is_some()
        || hints.open_world_hint.is_some();
    any.then_some(hints)
}

/// `getClient`: the connection a call goes through, resolved when the call runs.
pub type GetClient = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Arc<dyn McpToolCaller>, String>> + Send>>
        + Send
        + Sync,
>;

/// What [`create_mcp_tool_definition`] needs of the server and the tool.
pub struct McpToolDefinitionOptions {
    /// The server, as configured; part of the label and of the error text.
    pub server: String,
    /// The tool as the server declared it.
    pub tool: McpTool,
    /// The name the model calls, which the extension assigns so it stays unique.
    pub name: String,
    /// The server's exposure, which the tool inherits.
    pub exposure: McpExposure,
    /// The server's namespace, which codemode groups the tools under.
    pub namespace: ToolNamespace,
    /// The server's request timeout.
    pub timeout_ms: f64,
    /// The connection at call time.
    pub get_client: GetClient,
    /// Whether the server's resources can be read, so resource links name the reader tool.
    pub readable_resources: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// One MCP tool as an executable dpi tool.
#[must_use]
pub fn create_mcp_tool_definition(options: McpToolDefinitionOptions) -> ExecutableTool {
    let McpToolDefinitionOptions {
        server,
        tool,
        name,
        exposure,
        namespace,
        timeout_ms,
        get_client,
        readable_resources,
    } = options;
    let title = tool.title().map(str::to_owned).or_else(|| {
        tool.to_value()
            .get("annotations")
            .and_then(|annotations| annotations.get("title"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    });
    let annotations = to_tool_annotations(&tool);
    let label = format!("{server}/{}", tool.name());
    let description = match tool.description().map(str::trim) {
        Some(description) if !description.is_empty() => description.to_owned(),
        _ => match title {
            Some(title) if !title.is_empty() => title,
            _ => format!("MCP tool {} from server {server}", tool.name()),
        },
    };
    let mut definition = ToolDefinition::new(
        name,
        description,
        // An object schema, which an MCP `inputSchema` always is; emitted as the server wrote it.
        Schema::Unsafe {
            schema: JsonValue::Object(wire_object(dpi_mcp::normalize_mcp_input_schema(
                tool.input_schema(),
            ))),
        },
    );
    definition.label = label;
    definition.output_schema = Some(Schema::Unsafe {
        schema: JsonValue::Object(wire_object(dpi_mcp::create_mcp_result_schema(
            tool.output_schema()
                .map(|schema| serde_json::Value::Object(schema.clone()))
                .as_ref(),
        ))),
    });
    definition.exposure = to_tool_exposure(exposure);
    definition.namespace = Some(namespace);
    if let Some(annotations) = annotations {
        definition.annotations = annotations;
    }
    let tool_name = tool.name().to_owned();
    ExecutableTool::new(
        definition,
        Arc::new(move |invocation: ToolInvocation| {
            let server = server.clone();
            let tool_name = tool_name.clone();
            let get_client = Arc::clone(&get_client);
            let readable_resources = readable_resources.clone();
            Box::pin(async move {
                let client = get_client().await.map_err(ToolFailure::new)?;
                let controller = dpi_mcp::AbortController::new();
                let request = McpRequestOptions {
                    signal: Some(controller.signal()),
                    timeout_ms: Some(timeout_ms),
                    on_progress: invocation.on_update.clone().map(|on_update| {
                        let server = server.clone();
                        let tool_name = tool_name.clone();
                        Arc::new(move |progress: &ProgressNotification| {
                            let total = match progress.total {
                                Some(total) => format!("/{}", JsNumber::new(total).to_json_text()),
                                None => String::new(),
                            };
                            let text = progress.message.clone().unwrap_or_else(|| {
                                format!(
                                    "Progress {}{total}",
                                    JsNumber::new(progress.progress).to_json_text()
                                )
                            });
                            let mut details = JsonObject::new();
                            details.insert("server", server.as_str());
                            details.insert("tool", tool_name.as_str());
                            on_update(AgentToolResult {
                                content: vec![TextContent::new(text).into()],
                                details: Some(JsonValue::Object(details)),
                                ..AgentToolResult::default()
                            });
                        }) as dpi_mcp::client::ProgressListener
                    }),
                };
                let arguments = match invocation.arguments {
                    JsonValue::Object(object) => object
                        .iter()
                        .map(|(key, value)| {
                            (key.to_owned(), serde_json::Value::from(value.clone()))
                        })
                        .collect(),
                    // The model always sends named arguments; anything else is sent as none, which
                    // is the empty object the original passes for `params ?? {}`.
                    _ => serde_json::Map::new(),
                };
                let watcher = watch_cancel(&invocation.signal, &controller);
                let result = client
                    .call_tool(&tool_name, Some(arguments), &request)
                    .await
                    .map_err(|error| ToolFailure::new(error.message()));
                watcher.abort();
                let result = result?;
                Ok(convert_mcp_result(
                    &server,
                    &tool_name,
                    &result,
                    &ConvertMcpResultOptions {
                        save_output: None,
                        readable_resources: readable_resources
                            .as_ref()
                            .is_some_and(|readable| readable()),
                    },
                )
                .await)
            })
        }),
    )
}

/// Watches a cancellation token and aborts `controller` when it fires, the original's
/// `signal` on a request.
///
/// [`dpi_ai_core::CancelToken`] is a flag with no listener, so a task polls it. The caller aborts the
/// task once the request settles: the task cannot learn that from the controller, which it holds.
#[must_use]
pub fn watch_cancel(
    token: &dpi_ai_core::CancelToken,
    controller: &dpi_mcp::AbortController,
) -> tokio::task::JoinHandle<()> {
    let controller = controller.clone();
    let token = token.clone();
    tokio::spawn(async move {
        while !token.is_cancelled() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        controller.abort("cancelled");
    })
}
