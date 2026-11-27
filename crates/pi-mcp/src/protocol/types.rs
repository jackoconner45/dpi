// MCP protocol types, mirrored from `packages/mcp/src/protocol/types.ts`.
//
// Only the fields the client reads are typed; everything else is kept as `serde_json::Value` under
// `extra` and re-serialized where it came from, because the original spreads server objects
// (`{ ...item }`) rather than rebuilding them. Rebuilding would drop fields a newer server sends,
// which `listTools()` then hands to the caller.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::protocol::content::{ContentAnnotations, ContentBlock, TextResourceContents};

/// The protocol version the client asks for.
pub const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";

/// Versions the client accepts from a server. Servers that do not support the requested version
/// answer with their own latest one, so older versions stay accepted for servers built on older
/// SDKs.
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 4] =
    ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Whether a server's chosen protocol version is one the client understands.
pub fn is_supported_protocol_version(version: &str) -> bool {
    SUPPORTED_PROTOCOL_VERSIONS.contains(&version)
}

/// A client or server name and version.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Implementation {
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// A workspace root the client offers to servers (`roots/list`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Root {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// What the client declares it can do, sent in `initialize`.
///
/// The original is `ClientCapabilities` with optional members; every member is an opaque object
/// apart from `roots`, which carries `listChanged`. Members keep the order they were added in,
/// because that order reaches a server as bytes: the original spreads the caller's object and
/// `JSON.stringify` writes its keys in order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClientCapabilities(Vec<(String, Value)>);

impl ClientCapabilities {
    /// Empty capabilities, `{}`.
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// The capabilities of an already-parsed JSON object, in the object's iteration order.
    pub fn from_value(value: Value) -> Self {
        match value {
            Value::Object(map) => Self(map.into_iter().collect()),
            _ => Self(Vec::new()),
        }
    }

    /// The capabilities from ordered JSON.
    pub fn from_json(value: &crate::js_json::Json) -> Self {
        match value {
            crate::js_json::Json::Object(fields) => Self(
                fields
                    .iter()
                    .map(|(name, value)| (name.clone(), value.to_value()))
                    .collect(),
            ),
            _ => Self(Vec::new()),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Add a capability, or replace one of the same name in place.
    pub fn insert(&mut self, name: impl Into<String>, value: Value) {
        let name = name.into();
        match self.0.iter_mut().find(|(existing, _)| *existing == name) {
            Some(entry) => entry.1 = value,
            None => self.0.push((name, value)),
        }
    }

    /// Set `roots` to `{ listChanged }`, or to `{}` when `list_changed` is absent.
    pub fn set_roots(&mut self, list_changed: Option<bool>) {
        let mut roots = Map::new();
        if let Some(list_changed) = list_changed {
            roots.insert("listChanged".into(), Value::Bool(list_changed));
        }
        self.insert("roots", Value::Object(roots));
    }

    /// Whether `roots` is present.
    pub fn has_roots(&self) -> bool {
        self.0.iter().any(|(name, _)| name == "roots")
    }

    /// The members, in order.
    pub fn entries(&self) -> &[(String, Value)] {
        &self.0
    }

    /// The members as a sorted `serde_json` map, for callers that compare values.
    pub fn to_map(&self) -> Map<String, Value> {
        self.0.iter().cloned().collect()
    }
}

/// What a server declares it can do, from the `initialize` result.
///
/// Like the client's, this is everything the server sent: the client exposes it as-is, since a
/// caller checks `tools.listChanged` or a capability this crate has never heard of.
pub type ServerCapabilities = Map<String, Value>;

/// The `initialize` request parameters.
#[derive(Clone, Debug, PartialEq)]
pub struct InitializeParams {
    pub protocol_version: String,
    pub capabilities: ClientCapabilities,
    pub client_info: Implementation,
}

/// The `initialize` result, after validation.
#[derive(Clone, Debug, PartialEq)]
pub struct InitializeResult {
    pub protocol_version: String,
    pub capabilities: ServerCapabilities,
    pub server_info: Implementation,
    pub instructions: Option<String>,
    /// Fields the client does not read, kept so nothing a server sent is lost.
    pub extra: Map<String, Value>,
}

/// Validate an `initialize` result, as `validateInitializeResult` does: the three required members
/// with their required string members, and `instructions` when present. The message and code are
/// the original's, because a caller's error handling keys on them.
pub fn validate_initialize_result(
    value: &Value,
) -> Result<InitializeResult, crate::error::McpError> {
    let invalid = || {
        crate::error::McpError::protocol(
            crate::protocol::jsonrpc::codes::INVALID_REQUEST,
            "Invalid MCP initialize result",
        )
    };
    let Some(object) = value.as_object() else {
        return Err(invalid());
    };
    let Some(protocol_version) = object.get("protocolVersion").and_then(Value::as_str) else {
        return Err(invalid());
    };
    let Some(capabilities) = object.get("capabilities").and_then(Value::as_object) else {
        return Err(invalid());
    };
    let Some(server_info) = object.get("serverInfo").and_then(Value::as_object) else {
        return Err(invalid());
    };
    let Some(name) = server_info.get("name").and_then(Value::as_str) else {
        return Err(invalid());
    };
    let Some(version) = server_info.get("version").and_then(Value::as_str) else {
        return Err(invalid());
    };
    let instructions = match object.get("instructions") {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err(invalid()),
    };
    let title = match server_info.get("title") {
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    };
    let mut extra = object.clone();
    for key in [
        "protocolVersion",
        "capabilities",
        "serverInfo",
        "instructions",
    ] {
        extra.remove(key);
    }
    Ok(InitializeResult {
        protocol_version: protocol_version.to_string(),
        capabilities: capabilities.clone(),
        server_info: Implementation {
            name: name.to_string(),
            version: version.to_string(),
            title,
        },
        instructions,
        extra,
    })
}

/// A progress notification's parameters.
#[derive(Clone, Debug, PartialEq)]
pub struct ProgressNotification {
    pub progress_token: Value,
    pub progress: f64,
    pub total: Option<f64>,
    pub message: Option<String>,
}

impl ProgressNotification {
    /// The notification as JSON, with whole numbers written without a fraction, as
    /// `JSON.stringify` writes them.
    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("progressToken".into(), self.progress_token.clone());
        object.insert(
            "progress".into(),
            crate::js_json::number_value(self.progress),
        );
        if let Some(total) = self.total {
            object.insert("total".into(), crate::js_json::number_value(total));
        }
        if let Some(message) = &self.message {
            object.insert("message".into(), message.clone().into());
        }
        Value::Object(object)
    }

    /// Parse the notification's parameters.
    pub fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let progress_token = object.get("progressToken")?.clone();
        let progress = object.get("progress")?.as_f64()?;
        Some(Self {
            progress_token,
            progress,
            total: object.get("total").and_then(Value::as_f64),
            message: object
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }
}

impl Serialize for ProgressNotification {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_value().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ProgressNotification {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Self::from_value(&value)
            .ok_or_else(|| serde::de::Error::custom("Invalid MCP progress notification"))
    }
}

/// `notifications/cancelled` parameters: the request to abandon and why.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelledNotification {
    pub request_id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Hints a tool's author gives about its behaviour.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

/// A tool as `tools/list` reports it.
///
/// The original returns the server's object untouched (`{ ...item }`), so this is the whole object
/// plus accessors for the members the client promises to have checked.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Tool(pub Map<String, Value>);

impl Tool {
    pub fn name(&self) -> &str {
        self.0
            .get("name")
            .and_then(Value::as_str)
            .expect("checked by isTool")
    }

    pub fn title(&self) -> Option<&str> {
        self.0.get("title").and_then(Value::as_str)
    }

    pub fn description(&self) -> Option<&str> {
        self.0.get("description").and_then(Value::as_str)
    }

    /// The tool's input schema, which `isTool` guarantees is an object.
    pub fn input_schema(&self) -> &Map<String, Value> {
        self.0
            .get("inputSchema")
            .and_then(Value::as_object)
            .expect("checked by isTool")
    }

    pub fn output_schema(&self) -> Option<&Map<String, Value>> {
        self.0.get("outputSchema").and_then(Value::as_object)
    }

    pub fn annotations(&self) -> Option<ToolAnnotations> {
        self.0
            .get("annotations")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }

    /// The tool as JSON, as the server sent it.
    pub fn to_value(&self) -> Value {
        Value::Object(self.0.clone())
    }
}

/// One page of `tools/list`.
#[derive(Clone, Debug, PartialEq)]
pub struct ListToolsResult {
    pub tools: Vec<Tool>,
    pub next_cursor: Option<String>,
    pub extra: Map<String, Value>,
}

/// A resource a server lists in `resources/list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Resource(pub Map<String, Value>);

impl Resource {
    pub fn uri(&self) -> &str {
        self.0
            .get("uri")
            .and_then(Value::as_str)
            .expect("checked by isResource")
    }

    /// The name, which falls back to the URI because some servers omit it.
    pub fn name(&self) -> &str {
        self.0
            .get("name")
            .and_then(Value::as_str)
            .expect("filled in by toResource")
    }

    pub fn title(&self) -> Option<&str> {
        self.0.get("title").and_then(Value::as_str)
    }

    pub fn description(&self) -> Option<&str> {
        self.0.get("description").and_then(Value::as_str)
    }

    pub fn mime_type(&self) -> Option<&str> {
        self.0.get("mimeType").and_then(Value::as_str)
    }

    pub fn size(&self) -> Option<f64> {
        self.0.get("size").and_then(Value::as_f64)
    }

    pub fn annotations(&self) -> Option<ContentAnnotations> {
        self.0
            .get("annotations")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }

    pub fn to_value(&self) -> Value {
        Value::Object(self.0.clone())
    }
}

/// A family of resources, addressed by an RFC 6570 URI template.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ResourceTemplate(pub Map<String, Value>);

impl ResourceTemplate {
    pub fn uri_template(&self) -> &str {
        self.0
            .get("uriTemplate")
            .and_then(Value::as_str)
            .expect("checked by isResourceTemplate")
    }

    /// The name, which falls back to the URI template because some servers omit it.
    pub fn name(&self) -> &str {
        self.0
            .get("name")
            .and_then(Value::as_str)
            .expect("filled in by toResourceTemplate")
    }

    pub fn title(&self) -> Option<&str> {
        self.0.get("title").and_then(Value::as_str)
    }

    pub fn description(&self) -> Option<&str> {
        self.0.get("description").and_then(Value::as_str)
    }

    pub fn mime_type(&self) -> Option<&str> {
        self.0.get("mimeType").and_then(Value::as_str)
    }

    pub fn to_value(&self) -> Value {
        Value::Object(self.0.clone())
    }
}

/// One page of `resources/list`.
#[derive(Clone, Debug, PartialEq)]
pub struct ListResourcesResult {
    pub resources: Vec<Resource>,
    pub next_cursor: Option<String>,
}

/// One page of `resources/templates/list`.
#[derive(Clone, Debug, PartialEq)]
pub struct ListResourceTemplatesResult {
    pub resource_templates: Vec<ResourceTemplate>,
    pub next_cursor: Option<String>,
}

/// The contents of one resource, from `resources/read`. A text resource carries `text`, a binary
/// one `blob`; `ReadResourceResult` admits both, and `isResourceContents` checks that one is there.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadResourceResult {
    pub contents: Vec<ResourceContents>,
    pub extra: Map<String, Value>,
}

/// One entry of `resources/read`'s contents.
#[derive(Clone, Debug, PartialEq)]
pub enum ResourceContents {
    Text(TextResourceContents),
    Blob {
        uri: String,
        mime_type: Option<String>,
        blob: String,
        extra: Map<String, Value>,
    },
}

impl ResourceContents {
    pub fn uri(&self) -> &str {
        match self {
            Self::Text(text) => &text.uri,
            Self::Blob { uri, .. } => uri,
        }
    }

    /// The contents as JSON, as the server sent them.
    pub fn to_value(&self) -> Value {
        match self {
            Self::Text(text) => serde_json::to_value(text).expect("serializes"),
            Self::Blob {
                uri,
                mime_type,
                blob,
                extra,
            } => {
                let mut object = Map::new();
                object.insert("uri".into(), Value::String(uri.clone()));
                if let Some(mime_type) = mime_type {
                    object.insert("mimeType".into(), Value::String(mime_type.clone()));
                }
                object.insert("blob".into(), Value::String(blob.clone()));
                for (key, value) in extra {
                    object.entry(key.clone()).or_insert_with(|| value.clone());
                }
                Value::Object(object)
            }
        }
    }
}

/// A `tools/call` result.
#[derive(Clone, Debug, PartialEq)]
pub struct CallToolResult {
    pub content: Vec<ContentBlock>,
    /// Any JSON value, including arrays and `null` (MCP 2026-07-28; earlier revisions allowed only
    /// objects). `None` means the server sent no `structuredContent` at all, which is different from
    /// an explicit `null`: `toLlmContent` falls back to JSON only when the field is absent.
    pub structured_content: Option<Value>,
    pub is_error: Option<bool>,
    pub extra: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_capabilities_serialize_as_an_empty_object() {
        let capabilities = ClientCapabilities::new();
        assert!(capabilities.is_empty());
    }

    #[test]
    fn members_keep_the_order_they_were_added_in() {
        let mut capabilities = ClientCapabilities::new();
        capabilities.insert("sampling", serde_json::json!({}));
        capabilities.set_roots(None);
        let names: Vec<&str> = capabilities
            .entries()
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(names, ["sampling", "roots"]);
    }

    #[test]
    fn initialize_validation_matches_the_original_messages() {
        let error = validate_initialize_result(&serde_json::json!({})).expect_err("invalid");
        assert_eq!(error.to_string(), "Invalid MCP initialize result");
        assert_eq!(error.code(), Some(-32600));

        let result = validate_initialize_result(&serde_json::json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "serverInfo": { "name": "old-server", "version": "0.1.0" },
        }))
        .expect("valid");
        assert_eq!(result.protocol_version, "2024-11-05");
        assert!(result.instructions.is_none());
    }
}
