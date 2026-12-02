// MCP resources as pi tools, ported from `extensions/mcp/resources.ts`.
//
// Through the tools Codex and opencode use: `list_mcp_resources`, `list_mcp_resource_templates` and
// `read_mcp_resource`. They take a `server` argument and cover every connected server with
// resources, so models trained on those tools use them unchanged.
//
// Listings are JSON, as in Codex: `{ server?, resources: [{ server, ...resource }], nextCursor? }`.
// With a `server`, one page is listed and `cursor` continues it; without, every page of every
// server. MCP App resources (`ui://` URIs and `profile=mcp-app` HTML) are left out, since they are
// user interfaces for hosts that render them, and so are icons. Read resources become text and
// images for the model; binary resources are saved to temp files. Scripts get the JSON payloads.
//
// ## Why the schemas are raw
//
// The original writes these schemas as object literals and casts them to TypeBox's `TSchema`. Here
// they are [`Schema::Unsafe`] values parsed from the same literals, so the model is sent exactly
// what the original sends.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use dpi_agent::{AgentToolResult, ToolFailure};
use dpi_ai_core::content::TextContent;
use dpi_ai_core::{JsonObject, JsonValue};
use dpi_mcp::protocol::content::{ContentBlock, EmbeddedResource, LlmContent};
use dpi_mcp::protocol::types::{
    ListResourceTemplatesResult, ListResourcesResult, ReadResourceResult, Resource,
    ResourceContents, ResourceTemplate,
};
use dpi_mcp::{McpError, McpRequestOptions};

use crate::core::tools::tool_definition_wrapper::{ExecutableTool, ToolInvocation};
use crate::extensions::mcp::config::McpExposure;
use crate::extensions::mcp::tools::{
    McpToolDetails, TempFileSaver, to_tool_exposure, watch_cancel,
};
use crate::extensions::tool_definition::{ToolAnnotations, ToolDefinition, ToolNamespace};
use crate::typebox::Schema;

pub use crate::mcp_servers::{
    LIST_MCP_RESOURCE_TEMPLATES_TOOL, LIST_MCP_RESOURCES_TOOL, READ_MCP_RESOURCE_TOOL,
};

/// A connected server that offers resources.
#[async_trait]
pub trait McpResourceServer: Send + Sync {
    /// The server's configured name, which the tools take as their `server` argument.
    fn name(&self) -> &str;

    /// The server's request timeout.
    fn timeout_ms(&self) -> f64;

    /// One page of `resources/list`.
    async fn resources_page(
        &self,
        cursor: Option<&str>,
        options: &McpRequestOptions,
    ) -> Result<ListResourcesResult, McpError>;

    /// One page of `resources/templates/list`.
    async fn resource_templates_page(
        &self,
        cursor: Option<&str>,
        options: &McpRequestOptions,
    ) -> Result<ListResourceTemplatesResult, McpError>;

    /// Every resource of every page.
    async fn all_resources(&self, options: &McpRequestOptions) -> Result<Vec<Resource>, McpError>;

    /// Every template of every page.
    async fn all_resource_templates(
        &self,
        options: &McpRequestOptions,
    ) -> Result<Vec<ResourceTemplate>, McpError>;

    /// `resources/read`.
    async fn read_resource(
        &self,
        uri: &str,
        options: &McpRequestOptions,
    ) -> Result<ReadResourceResult, McpError>;
}

/// The servers whose resources the tools reach, at call time.
pub type ResourceServers = Arc<dyn Fn() -> Vec<Arc<dyn McpResourceServer>> + Send + Sync>;

/// How [`create_mcp_resource_tool_definitions`] builds the three tools.
pub struct McpResourceToolOptions {
    /// The exposure the tools inherit from the servers they reach.
    pub exposure: McpExposure,
    /// The servers with resources, resolved on every call.
    pub servers: ResourceServers,
}

/// MCP App user interfaces, which only hosts that render them can use.
fn is_mcp_app_resource(item: &serde_json::Map<String, serde_json::Value>) -> bool {
    let uri = item
        .get("uri")
        .or_else(|| item.get("uriTemplate"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if uri.starts_with("ui://") {
        return true;
    }
    // `/;\s*profile\s*=\s*"?mcp-app"?/i`: a `;profile=mcp-app` media-type parameter, quoted or not.
    let Some(mime_type) = item.get("mimeType").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let lower = mime_type.to_lowercase();
    let Some(rest) = lower.split_once(';').map(|(_, rest)| rest) else {
        return false;
    };
    rest.trim_start().starts_with("profile") && {
        let after = rest.trim_start()["profile".len()..].trim_start();
        after.starts_with('=') && {
            let value = after[1..].trim_start();
            value.starts_with("mcp-app")
        }
    }
}

/// A listed resource or template without `_meta` and icons, tagged with its server.
fn listed(server: &str, item: &serde_json::Map<String, serde_json::Value>) -> JsonObject {
    let mut object = JsonObject::new();
    object.insert("server", server);
    for (key, value) in item {
        // The server's field order, as the original's spread keeps it; `_meta` and icons are the
        // two it drops.
        if key != "_meta" && key != "icons" {
            object.insert(key.as_str(), value.clone());
        }
    }
    object
}

/// A JSON schema written as a literal, which is how the original states these.
fn schema(text: &str) -> Schema {
    Schema::Unsafe {
        schema: JsonValue::parse(text).expect("the schema literal is JSON"),
    }
}

/// A schema literal that reuses [`LISTING_ERRORS`], which the original writes once and spreads into
/// the two listing output schemas.
fn schema_with_listing_errors(text: &str) -> Schema {
    schema(&text.replace("__LISTING_ERRORS__", LISTING_ERRORS))
}

const LIST_PARAMETERS: &str = r#"{
  "type": "object",
  "properties": {
    "server": { "type": "string", "description": "MCP server name. Omit to list every server with resources." },
    "cursor": { "type": "string", "description": "Opaque cursor from a previous call with the same server; omit for the first page." }
  },
  "additionalProperties": false
}"#;

const READ_PARAMETERS: &str = r#"{
  "type": "object",
  "properties": {
    "server": { "type": "string", "description": "MCP server name exactly as configured. Must match the 'server' field returned by list_mcp_resources." },
    "uri": { "type": "string", "description": "Resource URI to read. Must be one of the URIs returned by list_mcp_resources." }
  },
  "required": ["server", "uri"],
  "additionalProperties": false
}"#;

const LISTING_ERRORS: &str = r#"{
  "type": "array",
  "description": "Servers that could not be listed",
  "items": {
    "type": "object",
    "properties": { "server": { "type": "string" }, "error": { "type": "string" } },
    "required": ["server", "error"]
  }
}"#;

const LIST_OUTPUT_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "server": { "type": "string" },
    "resources": {
      "type": "array",
      "items": {
        "type": "object",
        "properties": {
          "server": { "type": "string" },
          "uri": { "type": "string" },
          "name": { "type": "string" },
          "title": { "type": "string" },
          "description": { "type": "string" },
          "mimeType": { "type": "string" },
          "size": { "type": "number" }
        },
        "required": ["server", "uri", "name"]
      }
    },
    "nextCursor": { "type": "string" },
    "errors": __LISTING_ERRORS__
  },
  "required": ["resources"]
}"#;

const LIST_TEMPLATES_OUTPUT_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "server": { "type": "string" },
    "resourceTemplates": {
      "type": "array",
      "items": {
        "type": "object",
        "properties": {
          "server": { "type": "string" },
          "uriTemplate": { "type": "string", "description": "RFC 6570 URI template" },
          "name": { "type": "string" },
          "title": { "type": "string" },
          "description": { "type": "string" },
          "mimeType": { "type": "string" }
        },
        "required": ["server", "uriTemplate", "name"]
      }
    },
    "nextCursor": { "type": "string" },
    "errors": __LISTING_ERRORS__
  },
  "required": ["resourceTemplates"]
}"#;

const READ_OUTPUT_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "server": { "type": "string" },
    "uri": { "type": "string" },
    "contents": {
      "type": "array",
      "items": {
        "anyOf": [
          {
            "type": "object",
            "properties": { "uri": { "type": "string" }, "mimeType": { "type": "string" }, "text": { "type": "string" } },
            "required": ["uri", "text"]
          },
          {
            "type": "object",
            "properties": {
              "uri": { "type": "string" },
              "mimeType": { "type": "string" },
              "blob": { "type": "string", "description": "base64" }
            },
            "required": ["uri", "blob"]
          }
        ]
      }
    }
  },
  "required": ["server", "uri", "contents"]
}"#;

/// `stringArgument`: a trimmed string argument, `None` when it is absent or blank.
fn string_argument(params: &JsonValue, key: &str) -> Result<Option<String>, ToolFailure> {
    let value = params.as_object().and_then(|object| object.get(key));
    let Some(value) = value else {
        return Ok(None);
    };
    let JsonValue::String(text) = value else {
        return Err(ToolFailure::new(format!("{key} must be a string")));
    };
    let text = text.trim();
    Ok((!text.is_empty()).then(|| text.to_owned()))
}

/// A tool's JSON payload as the model and a script receive it.
async fn json_result(tool: &str, server: Option<&str>, payload: JsonObject) -> AgentToolResult {
    let saved = dpi_mcp::limit_mcp_content(
        &[LlmContent::text(
            JsonValue::Object(payload.clone()).to_json_text(),
        )],
        Some(&TempFileSaver),
    )
    .await;
    AgentToolResult {
        content: saved.content.into_iter().map(model_content).collect(),
        details: Some(
            McpToolDetails {
                server: server.unwrap_or_default().to_owned(),
                tool: tool.to_owned(),
                full_output_path: saved.full_output_path,
            }
            .to_json(),
        ),
        structured_content: Some(JsonValue::Object(payload)),
        ..AgentToolResult::default()
    }
}

/// One block of model content as the agent's result content.
fn model_content(content: LlmContent) -> dpi_ai_core::content::UserContentBlock {
    match content {
        LlmContent::Text { text } => TextContent::new(text).into(),
        LlmContent::Image { data, mime_type } => {
            dpi_ai_core::content::ImageContent::new(data, mime_type).into()
        }
    }
}

/// The three resource tools. `servers` returns the servers whose resources they reach, at call time.
#[must_use]
pub fn create_mcp_resource_tool_definitions(
    options: McpResourceToolOptions,
) -> Vec<ExecutableTool> {
    let exposure = to_tool_exposure(options.exposure);
    let read_only = ToolAnnotations {
        read_only_hint: Some(true),
        ..ToolAnnotations::default()
    };
    let servers = options.servers;
    let find_server = {
        let servers = Arc::clone(&servers);
        Arc::new(move |name: &str| {
            let available = servers();
            if let Some(server) = available.iter().find(|server| server.name() == name) {
                return Ok(Arc::clone(server));
            }
            let names = available
                .iter()
                .map(|server| server.name().to_owned())
                .collect::<Vec<_>>()
                .join(", ");
            Err(ToolFailure::new(format!(
                "MCP server \"{name}\" has no resources{}",
                if names.is_empty() {
                    String::new()
                } else {
                    format!(". Servers with resources: {names}")
                }
            )))
        })
            as Arc<dyn Fn(&str) -> Result<Arc<dyn McpResourceServer>, ToolFailure> + Send + Sync>
    };

    let list_resources = {
        let servers = Arc::clone(&servers);
        let find_server = Arc::clone(&find_server);
        resource_tool(
            LIST_MCP_RESOURCES_TOOL,
            "Lists resources provided by MCP servers. Resources allow servers to share data that provides context to language models, such as files, database schemas, or application-specific information. Prefer resources over web search when possible.",
            LIST_PARAMETERS,
            schema_with_listing_errors(LIST_OUTPUT_SCHEMA),
            exposure,
            read_only,
            Arc::new(
                move |params: JsonValue, signal: Option<dpi_ai_core::CancelToken>| {
                    let servers = Arc::clone(&servers);
                    let find_server = Arc::clone(&find_server);
                    Box::pin(async move {
                        let server_name = string_argument(&params, "server")?;
                        let cursor = string_argument(&params, "cursor")?;
                        let payload = list_payload(
                            ListingKind::Resources,
                            server_name.as_deref(),
                            cursor.as_deref(),
                            &servers,
                            &find_server,
                            signal.as_ref(),
                        )
                        .await?;
                        Ok(
                            json_result(LIST_MCP_RESOURCES_TOOL, server_name.as_deref(), payload)
                                .await,
                        )
                    })
                },
            ),
        )
    };

    let list_templates = {
        let servers = Arc::clone(&servers);
        let find_server = Arc::clone(&find_server);
        resource_tool(
            LIST_MCP_RESOURCE_TEMPLATES_TOOL,
            "Lists resource templates provided by MCP servers. Parameterized resource templates allow servers to share data that takes parameters and provides context to language models, such as files, database schemas, or application-specific information. Prefer resource templates over web search when possible.",
            LIST_PARAMETERS,
            schema_with_listing_errors(LIST_TEMPLATES_OUTPUT_SCHEMA),
            exposure,
            read_only,
            Arc::new(
                move |params: JsonValue, signal: Option<dpi_ai_core::CancelToken>| {
                    let servers = Arc::clone(&servers);
                    let find_server = Arc::clone(&find_server);
                    Box::pin(async move {
                        let server_name = string_argument(&params, "server")?;
                        let cursor = string_argument(&params, "cursor")?;
                        let payload = list_payload(
                            ListingKind::Templates,
                            server_name.as_deref(),
                            cursor.as_deref(),
                            &servers,
                            &find_server,
                            signal.as_ref(),
                        )
                        .await?;
                        Ok(json_result(
                            LIST_MCP_RESOURCE_TEMPLATES_TOOL,
                            server_name.as_deref(),
                            payload,
                        )
                        .await)
                    })
                },
            ),
        )
    };

    let read_resource = {
        let find_server = Arc::clone(&find_server);
        resource_tool(
            READ_MCP_RESOURCE_TOOL,
            "Read a specific resource from an MCP server given the server name and resource URI.",
            READ_PARAMETERS,
            schema(READ_OUTPUT_SCHEMA),
            exposure,
            read_only,
            Arc::new(
                move |params: JsonValue, signal: Option<dpi_ai_core::CancelToken>| {
                    let find_server = Arc::clone(&find_server);
                    Box::pin(async move {
                        let server_name = string_argument(&params, "server")?;
                        let uri = string_argument(&params, "uri")?;
                        let Some(server_name) = server_name else {
                            return Err(ToolFailure::new("server must be provided"));
                        };
                        let Some(uri) = uri else {
                            return Err(ToolFailure::new("uri must be provided"));
                        };
                        let server = find_server(&server_name)?;
                        let controller = dpi_mcp::AbortController::new();
                        let request = McpRequestOptions {
                            signal: Some(controller.signal()),
                            timeout_ms: Some(server.timeout_ms()),
                            on_progress: None,
                        };
                        let watcher = signal
                            .as_ref()
                            .map(|token| watch_cancel(token, &controller));
                        let result = server.read_resource(&uri, &request).await;
                        if let Some(watcher) = watcher {
                            watcher.abort();
                        }
                        let result = result.map_err(|error| ToolFailure::new(error.message()))?;
                        // Several contents (for example a directory) are labeled with their URIs.
                        let mut blocks = Vec::with_capacity(result.contents.len());
                        for contents in &result.contents {
                            if result.contents.len() > 1 {
                                blocks.push(ContentBlock::Text {
                                    text: format!("{}:", contents.uri()),
                                    annotations: None,
                                    extra: serde_json::Map::new(),
                                });
                            }
                            blocks.push(ContentBlock::Resource {
                                resource: resource_of(contents),
                                annotations: None,
                                extra: serde_json::Map::new(),
                            });
                        }
                        let mut converted = dpi_mcp::to_mcp_model_content(
                            server.name(),
                            &blocks,
                            None,
                            &dpi_mcp::McpModelContentOptions {
                                save_output: Some(&TempFileSaver),
                                read_resource_tool: None,
                            },
                        )
                        .await;
                        if converted.is_empty() {
                            converted = vec![LlmContent::text(format!("Resource {uri} is empty."))];
                        }
                        let saved =
                            dpi_mcp::limit_mcp_content(&converted, Some(&TempFileSaver)).await;
                        let mut contents = Vec::with_capacity(result.contents.len());
                        for entry in &result.contents {
                            let mut value = entry.to_value();
                            if let serde_json::Value::Object(object) = &mut value {
                                object.remove("_meta");
                            }
                            contents.push(JsonValue::from(value));
                        }
                        let mut payload = JsonObject::new();
                        payload.insert("server", server.name());
                        payload.insert("uri", uri.as_str());
                        payload.insert("contents", JsonValue::Array(contents));
                        Ok(AgentToolResult {
                            content: saved.content.into_iter().map(model_content).collect(),
                            details: Some(
                                McpToolDetails {
                                    server: server.name().to_owned(),
                                    tool: READ_MCP_RESOURCE_TOOL.to_owned(),
                                    full_output_path: saved.full_output_path,
                                }
                                .to_json(),
                            ),
                            structured_content: Some(JsonValue::Object(payload)),
                            ..AgentToolResult::default()
                        })
                    })
                },
            ),
        )
    };

    vec![list_resources, list_templates, read_resource]
}

/// A resource tool's body: the arguments, the cancellation token, and the result.
type ResourceExecute = Arc<
    dyn Fn(
            JsonValue,
            Option<dpi_ai_core::CancelToken>,
        ) -> Pin<Box<dyn Future<Output = Result<AgentToolResult, ToolFailure>> + Send>>
        + Send
        + Sync,
>;

/// One of the three resource tools, with its declaration.
fn resource_tool(
    name: &str,
    description: &str,
    parameters: &str,
    output_schema: Schema,
    exposure: crate::extensions::tool_definition::ToolExposure,
    annotations: ToolAnnotations,
    execute: ResourceExecute,
) -> ExecutableTool {
    let mut definition = ToolDefinition::new(name, description, schema(parameters));
    definition.output_schema = Some(output_schema);
    definition.exposure = exposure;
    definition.annotations = annotations;
    // The tools read MCP resources, not the tools of one server, so no namespace groups them.
    definition.namespace = None::<ToolNamespace>;
    ExecutableTool::new(
        definition,
        Arc::new(move |invocation: ToolInvocation| {
            execute(
                invocation.arguments.clone(),
                Some(invocation.signal.clone()),
            )
        }),
    )
}

/// One page of a listing method.
struct Page {
    /// The page's items, as the server sent them.
    items: Vec<serde_json::Value>,
    /// The cursor of the next page, when there is one.
    next_cursor: Option<String>,
}

/// Which listing a call asks for: `resources/list` or `resources/templates/list`.
#[derive(Clone, Copy)]
enum ListingKind {
    Resources,
    Templates,
}

impl ListingKind {
    /// The payload member the items are written under.
    fn key(self) -> &'static str {
        match self {
            ListingKind::Resources => "resources",
            ListingKind::Templates => "resourceTemplates",
        }
    }

    /// One page of `server`.
    async fn page(
        self,
        server: &Arc<dyn McpResourceServer>,
        cursor: Option<&str>,
        options: &McpRequestOptions,
    ) -> Result<Page, McpError> {
        match self {
            ListingKind::Resources => {
                let page = server.resources_page(cursor, options).await?;
                Ok(Page {
                    items: page.resources.iter().map(Resource::to_value).collect(),
                    next_cursor: page.next_cursor,
                })
            }
            ListingKind::Templates => {
                let page = server.resource_templates_page(cursor, options).await?;
                Ok(Page {
                    items: page
                        .resource_templates
                        .iter()
                        .map(ResourceTemplate::to_value)
                        .collect(),
                    next_cursor: page.next_cursor,
                })
            }
        }
    }

    /// Every item of every page of `server`.
    async fn all(
        self,
        server: &Arc<dyn McpResourceServer>,
        options: &McpRequestOptions,
    ) -> Result<Vec<serde_json::Value>, McpError> {
        match self {
            ListingKind::Resources => Ok(server
                .all_resources(options)
                .await?
                .iter()
                .map(Resource::to_value)
                .collect()),
            ListingKind::Templates => Ok(server
                .all_resource_templates(options)
                .await?
                .iter()
                .map(ResourceTemplate::to_value)
                .collect()),
        }
    }
}

/// The pages of one server, or of every server.
#[allow(clippy::type_complexity)] // The lookup's shape is its signature; an alias hides the one call.
async fn list_payload(
    kind: ListingKind,
    server_name: Option<&str>,
    cursor: Option<&str>,
    servers: &ResourceServers,
    find_server: &Arc<
        dyn Fn(&str) -> Result<Arc<dyn McpResourceServer>, ToolFailure> + Send + Sync,
    >,
    signal: Option<&dpi_ai_core::CancelToken>,
) -> Result<JsonObject, ToolFailure> {
    let mut payload = JsonObject::new();
    if let Some(server_name) = server_name {
        let server = find_server(server_name)?;
        let controller = dpi_mcp::AbortController::new();
        let request = McpRequestOptions {
            signal: Some(controller.signal()),
            timeout_ms: Some(server.timeout_ms()),
            on_progress: None,
        };
        let watcher = signal.map(|token| watch_cancel(token, &controller));
        let result = kind.page(&server, cursor, &request).await;
        if let Some(watcher) = watcher {
            watcher.abort();
        }
        let result = result.map_err(|error| ToolFailure::new(error.message()))?;
        payload.insert("server", server.name());
        payload.insert(
            kind.key(),
            JsonValue::Array(
                result
                    .items
                    .iter()
                    .filter_map(visible_json)
                    .map(|item| JsonValue::Object(listed(server.name(), &item)))
                    .collect(),
            ),
        );
        if let Some(next_cursor) = result.next_cursor {
            payload.insert("nextCursor", next_cursor);
        }
        return Ok(payload);
    }
    if cursor.is_some() {
        return Err(ToolFailure::new(
            "cursor can only be used when a server is specified",
        ));
    }
    let mut ordered = servers();
    ordered.sort_by(|a, b| a.name().cmp(b.name()));
    let mut items = Vec::new();
    let mut errors = Vec::new();
    for server in ordered {
        let controller = dpi_mcp::AbortController::new();
        let request = McpRequestOptions {
            signal: Some(controller.signal()),
            timeout_ms: Some(server.timeout_ms()),
            on_progress: None,
        };
        let watcher = signal.map(|token| watch_cancel(token, &controller));
        let outcome = kind.all(&server, &request).await;
        if let Some(watcher) = watcher {
            watcher.abort();
        }
        match outcome {
            Ok(found) => items.extend(
                found
                    .iter()
                    .filter_map(visible_json)
                    .map(|item| JsonValue::Object(listed(server.name(), &item))),
            ),
            Err(error) => {
                let mut entry = JsonObject::new();
                entry.insert("server", server.name());
                entry.insert("error", error.message());
                errors.push(JsonValue::Object(entry));
            }
        }
    }
    payload.insert(kind.key(), JsonValue::Array(items));
    if !errors.is_empty() {
        payload.insert("errors", JsonValue::Array(errors));
    }
    Ok(payload)
}

/// A listed item when it is not an MCP App resource, which the tools leave out.
fn visible_json(value: &serde_json::Value) -> Option<serde_json::Map<String, serde_json::Value>> {
    let serde_json::Value::Object(object) = value else {
        return None;
    };
    (!is_mcp_app_resource(object)).then(|| object.clone())
}

/// The contents of a read resource as an embedded resource block.
fn resource_of(contents: &ResourceContents) -> EmbeddedResource {
    match contents {
        ResourceContents::Text(text) => {
            let mut text = text.clone();
            // A `_meta` on the contents is not part of the resource the model reads.
            text.meta = None;
            EmbeddedResource::Text(text)
        }
        ResourceContents::Blob {
            uri,
            mime_type,
            blob,
            extra,
        } => EmbeddedResource::Blob(dpi_mcp::protocol::content::BlobResourceContents {
            uri: uri.clone(),
            mime_type: mime_type.clone(),
            blob: blob.clone(),
            meta: None,
            extra: extra.clone(),
        }),
    }
}
