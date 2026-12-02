// The oracle: this crate's MCP tools and resource tools against the original's.
//
// Every expectation in `tests/fixtures/coding_agent_mcp.json` was recorded by
// `tools/suites/coding_agent_mcp.mjs` from the real TypeScript: `extensions/mcp/tools.ts`'s
// `toToolExposure`, `convertMcpResult` and `createMcpToolDefinition`, and
// `extensions/mcp/resources.ts`'s `createMcpResourceToolDefinitions`.
//
// What makes the comparison fair rather than convenient:
//
//   * **The definitions are driven, not inspected.** The recorded tool definitions ran
//     `execute()` against a stub client that answered a tool call and reported two progress
//     notifications; the recorded resource tools ran against stub servers that recorded every
//     method they were asked for. The test replays the same scripts.
//   * **The schemas are compared as text.** `parameters` and `outputSchema` are what the model is
//     sent, so they are compared byte for byte - in sorted-key form, because the port's JSON objects
//     are `serde_json` maps at the dpi-mcp boundary and cannot keep the server's key order. The
//     unsorted text is parsed and compared as well, so nothing is merely reordered away.
//   * **Saved output is compared.** A converted result that truncates text or writes a binary
//     resource records what the saver was handed, so a changed extension or encoding fails.
//   * **The one non-deterministic field is normalized.** A read resource's binary is saved to a real
//     temp file, whose name the original and the port cannot agree on; both sides' text is reduced to
//     `saved to <saved>` before the rest of the wording is compared.

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use dpi_agent::{AgentToolResult, ToolExecution};
use dpi_ai_core::{CancelToken, JsonValue};
use dpi_coding_agent::extensions::mcp::config::{McpConfigScope, McpExposure, McpServerEntry};
use dpi_coding_agent::extensions::mcp::index::{
    MAX_SERVERS_SECTION_CHARS, MCP_SERVERS_SECTION, McpServerListing, render_servers_section,
};
use dpi_coding_agent::extensions::mcp::resources::{
    McpResourceServer, McpResourceToolOptions, create_mcp_resource_tool_definitions,
};
use dpi_coding_agent::extensions::mcp::tools::{
    ConvertMcpResultOptions, McpToolCaller, McpToolDefinitionOptions, create_mcp_tool_definition,
    to_tool_exposure,
};
use dpi_coding_agent::extensions::tool_definition::ToolNamespace;
use dpi_coding_agent::mcp_servers::validate_mcp_server_config;
use dpi_coding_agent::typebox::to_json_schema;
use dpi_mcp::McpError;
use dpi_mcp::McpRequestOptions;
use dpi_mcp::output_limit::{McpOutputSaver, SavedData};
use dpi_mcp::protocol::content::{ContentBlock, TextResourceContents};
use dpi_mcp::protocol::types::{
    CallToolResult, ListResourceTemplatesResult, ListResourcesResult, ProgressNotification,
    ReadResourceResult, Resource, ResourceContents, ResourceTemplate, Tool,
};
use serde_json::{Map, Value, json};

fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_mcp.json");
    let text = std::fs::read_to_string(&path)
        .expect("run the coding_agent_mcp suite to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// A fixture string as the text the test needs.
fn text(value: &Value) -> &str {
    value.as_str().expect("a string")
}

/// Fixture JSON text as this crate's ordered JSON value.
fn parse(text: &str) -> JsonValue {
    JsonValue::parse(text).expect("fixture text is JSON")
}

/// A save the recorded result asked of its saver.
#[derive(Default)]
struct RecordingSaver {
    saved: Mutex<Vec<Value>>,
}

#[async_trait]
impl McpOutputSaver for RecordingSaver {
    async fn save(&self, data: SavedData<'_>, extension: &str) -> Result<String, McpError> {
        let data = match data {
            SavedData::Text(text) => text.to_owned(),
            SavedData::Bytes(bytes) => format!("<{}>", BASE64.encode(bytes)),
        };
        self.saved
            .lock()
            .expect("saved")
            .push(json!({ "data": data, "extension": extension }));
        Ok(format!("/tmp/saved{extension}"))
    }
}

/// The exposure names and the exposure each maps to.
#[test]
fn exposure_mapping() {
    let fixture = fixture();
    for case in fixture["exposureMapping"].as_array().expect("cases") {
        let exposure = McpExposure::parse(text(&case["exposure"])).expect("a known exposure");
        assert_eq!(
            to_tool_exposure(exposure).as_str(),
            text(&case["toolExposure"]),
            "exposure {}",
            case["exposure"]
        );
    }
}

/// `convertMcpResult`: content, details, the script result and the error flag.
#[tokio::test]
async fn convert_result() {
    let fixture = fixture();
    for case in fixture["convertResult"].as_array().expect("cases") {
        let result = dpi_mcp::client::validate_call_tool_result(
            &serde_json::from_str(text(&case["resultText"])).expect("the result is JSON"),
        )
        .expect("a valid CallToolResult");
        let saver = Arc::new(RecordingSaver::default());
        let options = ConvertMcpResultOptions {
            save_output: Some(Arc::clone(&saver) as Arc<dyn McpOutputSaver>),
            readable_resources: case["options"]["readableResources"].as_bool() == Some(true),
        };
        let converted = dpi_coding_agent::extensions::mcp::tools::convert_mcp_result(
            "docs", "t", &result, &options,
        )
        .await;
        assert_eq!(
            serde_json::to_value(&converted.content).expect("content serializes"),
            case["content"],
            "content of {}",
            case["name"]
        );
        assert_eq!(
            converted
                .details
                .map(|details| serde_json::to_value(details).expect("serializes")),
            Some(case["details"].clone()),
            "details of {}",
            case["name"]
        );
        assert_eq!(
            converted
                .structured_content
                .map(|content| serde_json::to_value(content).expect("serializes")),
            Some(case["structuredContent"].clone()),
            "structured content of {}",
            case["name"]
        );
        assert_eq!(
            converted.is_error,
            case["isError"].as_bool(),
            "isError of {}",
            case["name"]
        );
        let saved = saver.saved.lock().expect("saved").clone();
        assert_eq!(
            Value::Array(saved),
            case["saved"],
            "saves of {}",
            case["name"]
        );
    }
}

/// The tool's declaration, its progress updates and its converted result.
#[tokio::test]
async fn tool_definitions() {
    let fixture = fixture();
    for case in fixture["toolDefinitions"].as_array().expect("cases") {
        let tool = Tool(
            serde_json::from_str::<Value>(text(&case["toolText"]))
                .expect("the tool is JSON")
                .as_object()
                .expect("a tool object")
                .clone(),
        );
        let calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let caller = Arc::new(ScriptedCaller {
            calls: Arc::clone(&calls),
        });
        let definition = create_mcp_tool_definition(McpToolDefinitionOptions {
            server: "docs".to_owned(),
            tool,
            name: text(&case["name"]).to_owned(),
            exposure: McpExposure::Codemode,
            namespace: ToolNamespace {
                name: text(&case["namespace"]["name"]).to_owned(),
                aliases: case["namespace"]["aliases"]
                    .as_array()
                    .expect("aliases")
                    .iter()
                    .map(|alias| text(alias).to_owned())
                    .collect(),
                description: Some(text(&case["namespace"]["description"]).to_owned()),
                instructions: Some(text(&case["namespace"]["instructions"]).to_owned()),
            },
            timeout_ms: 1234.0,
            get_client: Arc::new(move || {
                let caller = Arc::clone(&caller);
                Box::pin(async move { Ok(caller as Arc<dyn McpToolCaller>) })
            }),
            readable_resources: None,
        });
        let declared = &definition.definition;
        assert_eq!(
            declared.label,
            text(&case["labelText"]),
            "label of {}",
            case["label"]
        );
        assert_eq!(
            declared.description,
            text(&case["description"]),
            "description of {}",
            case["label"]
        );
        assert_eq!(
            declared.exposure.as_str(),
            text(&case["exposure"]),
            "exposure of {}",
            case["label"]
        );
        let parameters = to_json_schema(&declared.parameters);
        assert_eq!(
            parameters.to_json_text(),
            text(&case["parametersSortedText"]),
            "parameters of {}",
            case["label"]
        );
        assert_eq!(
            serde_json::to_value(&parameters).expect("serializes"),
            serde_json::from_str::<Value>(text(&case["parametersText"])).expect("JSON"),
            "parameters content of {}",
            case["label"]
        );
        let output_schema =
            to_json_schema(declared.output_schema.as_ref().expect("an output schema"));
        assert_eq!(
            serde_json::to_value(&output_schema).expect("serializes"),
            serde_json::from_str::<Value>(text(&case["outputSchemaText"])).expect("JSON"),
            "output schema content of {}",
            case["label"]
        );
        let annotations = declared.annotations;
        let expected = &case["annotations"];
        assert_eq!(
            annotations.read_only_hint,
            expected["readOnlyHint"].as_bool(),
            "readOnlyHint of {}",
            case["label"]
        );
        assert_eq!(
            annotations.open_world_hint,
            expected["openWorldHint"].as_bool(),
            "openWorldHint of {}",
            case["label"]
        );
        assert_eq!(annotations.destructive_hint, None);
        assert_eq!(annotations.idempotent_hint, None);

        let updates: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&updates);
        let result = definition
            .into_agent_tool()
            .execute(ToolExecution {
                tool_call_id: "call-1",
                arguments: parse(r#"{"query":"x"}"#),
                signal: CancelToken::new(),
                on_update: Some(Arc::new(move |update: AgentToolResult| {
                    sink.lock()
                        .expect("updates")
                        .push(serde_json::to_value(&update).expect("serializes"));
                })),
            })
            .await
            .expect("the stub call succeeds");
        let recorded = calls.lock().expect("calls").clone();
        assert_eq!(recorded.len(), 1, "one call for {}", case["label"]);
        assert_eq!(recorded[0]["name"], case["calls"][0]["name"]);
        assert_eq!(recorded[0]["args"], case["calls"][0]["args"]);
        assert_eq!(
            recorded[0]["timeoutMs"].as_f64(),
            case["calls"][0]["timeoutMs"].as_f64()
        );
        let updates = updates.lock().expect("updates").clone();
        let expected_updates: Vec<Value> = case["updates"]
            .as_array()
            .expect("updates")
            .iter()
            .map(|update| json!({ "content": update["content"], "details": update["details"] }))
            .collect();
        let actual_updates: Vec<Value> = updates
            .iter()
            .map(|update| json!({ "content": update["content"], "details": update["details"] }))
            .collect();
        assert_eq!(
            actual_updates, expected_updates,
            "updates of {}",
            case["label"]
        );
        assert_eq!(
            serde_json::to_value(&result.content).expect("serializes"),
            case["result"]["content"],
            "result content of {}",
            case["label"]
        );
        assert_eq!(
            result
                .details
                .map(|details| serde_json::to_value(details).expect("serializes")),
            Some(case["result"]["details"].clone())
        );
        assert_eq!(
            result
                .structured_content
                .map(|content| serde_json::to_value(content).expect("serializes")),
            Some(case["result"]["structuredContent"].clone())
        );
        assert_eq!(result.is_error, case["result"]["isError"].as_bool());
    }
}

/// The `mcp_servers` system-prompt section, and its size limits.
#[test]
fn servers_section() {
    let fixture = fixture();
    assert_eq!(
        fixture["maxServersSectionChars"].as_u64(),
        Some(MAX_SERVERS_SECTION_CHARS as u64)
    );
    assert_eq!(
        fixture["mcpServersSection"].as_str(),
        Some(MCP_SERVERS_SECTION)
    );
    for case in fixture["serversSection"].as_array().expect("cases") {
        let entries: Vec<(McpServerEntry, Option<String>)> = case["servers"]
            .as_array()
            .expect("servers")
            .iter()
            .map(|server| {
                let name = text(&server["name"]).to_owned();
                let config = validate_mcp_server_config(&name, &parse(text(&server["configText"])))
                    .expect("the fixture records valid entries");
                (
                    McpServerEntry {
                        name,
                        config,
                        source: "/agent/mcp.json".to_owned(),
                        scope: Some(McpConfigScope::Global),
                        overridden_by: None,
                    },
                    server["instructions"].as_str().map(str::to_owned),
                )
            })
            .collect();
        let listings: Vec<McpServerListing<'_>> = entries
            .iter()
            .map(|(entry, instructions)| McpServerListing {
                entry,
                instructions: instructions.as_deref(),
            })
            .collect();
        assert_eq!(
            render_servers_section(&listings),
            case["section"].as_str().map(str::to_owned),
            "section of {}",
            case["name"]
        );
    }
}

/// A client that answers one call and reports two progress notifications, as the suite's does.
struct ScriptedCaller {
    calls: Arc<Mutex<Vec<Value>>>,
}

#[async_trait]
impl McpToolCaller for ScriptedCaller {
    async fn call_tool(
        &self,
        name: &str,
        arguments: Option<Map<String, Value>>,
        options: &McpRequestOptions,
    ) -> Result<CallToolResult, McpError> {
        self.calls.lock().expect("calls").push(json!({
            "name": name,
            "args": arguments.unwrap_or_default(),
            "timeoutMs": options.timeout_ms,
        }));
        if let Some(on_progress) = &options.on_progress {
            on_progress(&ProgressNotification {
                progress_token: Value::Null,
                progress: 1.0,
                total: Some(3.0),
                message: None,
            });
            on_progress(&ProgressNotification {
                progress_token: Value::Null,
                progress: 2.0,
                total: None,
                message: Some("Halfway".to_owned()),
            });
        }
        Ok(CallToolResult {
            content: vec![ContentBlock::Text {
                text: "found it".to_owned(),
                annotations: None,
                extra: Map::new(),
            }],
            structured_content: None,
            is_error: None,
            extra: Map::new(),
        })
    }
}

/// The three resource tools' declarations.
#[test]
fn resource_definitions() {
    let fixture = fixture();
    let definitions = create_mcp_resource_tool_definitions(McpResourceToolOptions {
        exposure: McpExposure::Direct,
        servers: Arc::new(Vec::new),
    });
    let cases = fixture["resourceDefinitions"].as_array().expect("cases");
    assert_eq!(definitions.len(), cases.len());
    for (definition, case) in definitions.iter().zip(cases) {
        let declared = &definition.definition;
        assert_eq!(declared.name, text(&case["name"]));
        assert_eq!(declared.label, text(&case["label"]));
        assert_eq!(declared.description, text(&case["description"]));
        assert_eq!(declared.exposure.as_str(), text(&case["exposure"]));
        assert_eq!(
            to_json_schema(&declared.parameters).to_json_text(),
            text(&case["parametersText"]),
            "parameters of {}",
            case["name"]
        );
        assert_eq!(
            to_json_schema(declared.output_schema.as_ref().expect("an output schema"))
                .to_json_text(),
            text(&case["outputSchemaText"]),
            "output schema of {}",
            case["name"]
        );
        assert_eq!(
            declared.annotations.read_only_hint,
            case["annotations"]["readOnlyHint"].as_bool()
        );
    }
}

/// The resource tools against scripted servers: listings, reads, and their failures.
#[tokio::test]
async fn resource_calls() {
    let fixture = fixture();
    for case in fixture["resourceCalls"].as_array().expect("cases") {
        let servers: Vec<Arc<ScriptedServer>> = case["behaviours"]
            .as_array()
            .expect("behaviours")
            .iter()
            .map(|behaviour| Arc::new(ScriptedServer::new(behaviour.clone())))
            .collect();
        let exposed: Vec<Arc<dyn McpResourceServer>> = servers
            .iter()
            .map(|server| Arc::clone(server) as Arc<dyn McpResourceServer>)
            .collect();
        let definitions = create_mcp_resource_tool_definitions(McpResourceToolOptions {
            exposure: McpExposure::Deferred,
            servers: Arc::new(move || exposed.clone()),
        });
        let definition = definitions
            .into_iter()
            .find(|definition| definition.definition.name == text(&case["tool"]))
            .expect("the tool the case names");
        let outcome = definition
            .into_agent_tool()
            .execute(ToolExecution {
                tool_call_id: "call-1",
                arguments: parse(&case["params"].to_string()),
                signal: CancelToken::new(),
                on_update: None,
            })
            .await;
        match outcome {
            Ok(result) => {
                assert!(case["error"].is_null(), "{} should fail", case["name"]);
                let expected = &case["result"];
                assert_eq!(
                    normalize_json_text(&normalize_saved(
                        &serde_json::to_value(&result.content).expect("serializes")
                    )),
                    normalize_json_text(&normalize_saved(&expected["content"])),
                    "content of {}",
                    case["name"]
                );
                assert_eq!(
                    result
                        .details
                        .map(|details| serde_json::to_value(details).expect("serializes")),
                    Some(expected["details"].clone()),
                    "details of {}",
                    case["name"]
                );
                assert_eq!(
                    result
                        .structured_content
                        .map(|content| serde_json::to_value(content).expect("serializes")),
                    Some(expected["structuredContent"].clone()),
                    "structured content of {}",
                    case["name"]
                );
            }
            Err(failure) => {
                assert_eq!(
                    failure.message,
                    text(&case["error"]),
                    "error of {}",
                    case["name"]
                );
            }
        }
        let calls: Vec<Value> = servers
            .iter()
            .map(|server| json!({ "server": server.name(), "calls": server.calls.lock().expect("calls").clone() }))
            .collect();
        // Only servers that were reached record anything; the suite records every server, including
        // the ones a filtered listing never asks.
        let expected = case["calls"].as_array().expect("calls");
        assert_eq!(calls.len(), expected.len(), "servers of {}", case["name"]);
        for (actual, wanted) in calls.iter().zip(expected) {
            assert_eq!(actual["server"], wanted["server"]);
            assert_eq!(
                actual["calls"], wanted["calls"],
                "calls of server {} in {}",
                actual["server"], case["name"]
            );
        }
    }
}

/// Compares a JSON payload text block as JSON rather than as text.
///
/// A listing's model-facing text is `JSON.stringify` of the payload, and the port's payload objects
/// are `serde_json` maps when they come from dpi-mcp, so the keys are sorted where the server's order
/// would have been kept. The payload is compared as a value: nothing is lost, only reordered.
fn normalize_json_text(value: &Value) -> Value {
    let Some(blocks) = value.as_array() else {
        return value.clone();
    };
    Value::Array(
        blocks
            .iter()
            .map(|block| {
                let Some(text) = block["text"].as_str() else {
                    return block.clone();
                };
                match serde_json::from_str::<Value>(text) {
                    Ok(parsed) => json!({ "type": block["type"], "json": parsed }),
                    Err(_) => block.clone(),
                }
            })
            .collect(),
    )
}

/// Replaces a saved file's path, which the original and the port cannot agree on, with `<saved>`.
fn normalize_saved(value: &Value) -> Value {
    match value {
        Value::String(text) => {
            let mut out = String::with_capacity(text.len());
            let mut rest = text.as_str();
            while let Some(index) = rest.find("saved to ") {
                let (head, tail) = rest.split_at(index + "saved to ".len());
                out.push_str(head);
                match tail.find(']') {
                    Some(end) => {
                        out.push_str("<saved>");
                        rest = &tail[end..];
                    }
                    None => {
                        out.push_str("<saved>");
                        rest = "";
                    }
                }
            }
            out.push_str(rest);
            Value::String(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(normalize_saved).collect()),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, inner)| (key.clone(), normalize_saved(inner)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// A server that answers from one recorded behaviour and records every method asked of it.
struct ScriptedServer {
    name: String,
    behaviour: Value,
    calls: Mutex<Vec<Value>>,
}

impl ScriptedServer {
    fn new(behaviour: Value) -> Self {
        Self {
            name: behaviour["name"].as_str().expect("a name").to_owned(),
            behaviour,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn record(&self, entry: Value) {
        self.calls.lock().expect("calls").push(entry);
    }

    fn fail(&self) -> Option<McpError> {
        self.behaviour["fail"]
            .as_str()
            .map(|message| McpError::Transport(message.to_owned()))
    }

    fn resources(&self) -> Vec<Resource> {
        self.behaviour["resources"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|item| Resource(item.as_object().expect("an object").clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn templates(&self) -> Vec<ResourceTemplate> {
        self.behaviour["templates"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|item| ResourceTemplate(item.as_object().expect("an object").clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn next_cursor(&self) -> Option<String> {
        self.behaviour["nextCursor"].as_str().map(str::to_owned)
    }

    fn read(&self) -> Result<ReadResourceResult, McpError> {
        if let Some(message) = self.behaviour["readFail"].as_str() {
            return Err(McpError::Transport(message.to_owned()));
        }
        let contents = self.behaviour["read"]["contents"]
            .as_array()
            .map(|items| items.iter().map(resource_contents).collect())
            .unwrap_or_default();
        Ok(ReadResourceResult {
            contents,
            extra: Map::new(),
        })
    }
}

/// One recorded `resources/read` entry as the client would return it.
fn resource_contents(value: &Value) -> ResourceContents {
    let uri = value["uri"].as_str().expect("a uri").to_owned();
    let mime_type = value["mimeType"].as_str().map(str::to_owned);
    let meta = value.get("_meta").cloned();
    let mut extra = Map::new();
    if let Some(meta) = &meta {
        extra.insert("_meta".to_owned(), meta.clone());
    }
    match value["text"].as_str() {
        Some(text) => ResourceContents::Text(TextResourceContents {
            uri,
            mime_type,
            text: text.to_owned(),
            meta,
            extra,
        }),
        None => ResourceContents::Blob {
            uri,
            mime_type,
            blob: value["blob"].as_str().expect("a blob").to_owned(),
            extra,
        },
    }
}

#[async_trait]
impl McpResourceServer for ScriptedServer {
    fn name(&self) -> &str {
        &self.name
    }

    fn timeout_ms(&self) -> f64 {
        5000.0
    }

    async fn resources_page(
        &self,
        cursor: Option<&str>,
        _options: &McpRequestOptions,
    ) -> Result<ListResourcesResult, McpError> {
        self.record(json!({ "method": "resourcesPage", "cursor": cursor }));
        if let Some(error) = self.fail() {
            return Err(error);
        }
        Ok(ListResourcesResult {
            resources: self.resources(),
            next_cursor: self.next_cursor(),
        })
    }

    async fn resource_templates_page(
        &self,
        cursor: Option<&str>,
        _options: &McpRequestOptions,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        self.record(json!({ "method": "resourceTemplatesPage", "cursor": cursor }));
        if let Some(error) = self.fail() {
            return Err(error);
        }
        Ok(ListResourceTemplatesResult {
            resource_templates: self.templates(),
            next_cursor: self.next_cursor(),
        })
    }

    async fn all_resources(&self, _options: &McpRequestOptions) -> Result<Vec<Resource>, McpError> {
        self.record(json!({ "method": "allResources" }));
        if let Some(error) = self.fail() {
            return Err(error);
        }
        Ok(self.resources())
    }

    async fn all_resource_templates(
        &self,
        _options: &McpRequestOptions,
    ) -> Result<Vec<ResourceTemplate>, McpError> {
        self.record(json!({ "method": "allResourceTemplates" }));
        if let Some(error) = self.fail() {
            return Err(error);
        }
        Ok(self.templates())
    }

    async fn read_resource(
        &self,
        uri: &str,
        _options: &McpRequestOptions,
    ) -> Result<ReadResourceResult, McpError> {
        self.record(json!({ "method": "readResource", "uri": uri }));
        self.read()
    }
}
