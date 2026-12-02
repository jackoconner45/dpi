// The oracle: the bundled `codemode` extension against the original's recorded answers.
//
// `tools/suites/coding_agent_codemode_ext.mjs` runs the real `tool.ts`, `execute.ts` and `renderer.ts`,
// so nothing here is a hand-written expectation:
//
//   * `descriptions` - `createCodemodeDescription` over nine tool sets, each recorded with its inputs
//     beside its answer, so a divergence names the tool set that produced it.
//   * `declaration` - one tool's declaration, with its guidelines folded in.
//   * `toolDefinition` - the definition's metadata and schema.
//   * `reach` - `reachesTools` over scripts that do and do not use a discovery global.
//   * `executions` - six scripts through the real `dpi-codemode` sandbox and the tool's output pipeline.
//     The wall time and every call's duration are normalized, because both measure the machine; the
//     `==> text N/M <==` numbering, the nested-call records and what a call resolves to are compared
//     exactly.
//   * `renderer` - `codemodeRenderers.renderResult` rendered through `dpi-tui` at two widths.
//
// The *call* renderer is not covered: its script preview goes through `highlightCode`, which needs
// `highlight.js`, and the Rust port has no highlighting (see `core/tools/renderers/index.rs`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use dpi_agent::{AgentTool, AgentToolResult, ToolExecution, ToolFailure};
use dpi_ai_core::content::{ImageContent, UserContentBlock};
use dpi_ai_core::{JsonObject, JsonValue};
use dpi_codemode::declarations::Declaration;
use dpi_tui::terminal_image::TerminalCapabilities;
use serde_json::Value;

use dpi_coding_agent::core::tools::renderers::index::RenderEnv;
use dpi_coding_agent::extensions::codemode::execute::execute_codemode;
use dpi_coding_agent::extensions::codemode::renderer::CodemodeRenderers;
use dpi_coding_agent::extensions::codemode::tool::{
    CodemodeDescriptionOptions, CodemodeToolInput, CodemodeToolOptions,
    create_codemode_description, create_codemode_tool_definition, get_script_reach,
    to_codemode_declaration,
};
use dpi_coding_agent::extensions::tool_definition::{
    ExecuteToolOptions, ExtensionToolContext, ToolNamespace, ToolReach, ToolRenderContext,
    ToolRenderResultOptions,
};
use dpi_coding_agent::extensions::{AgentToolCallOutcome, ExtensionHost, ExtensionMode};
use dpi_coding_agent::modes::interactive::theme::theme::Theme;
use dpi_coding_agent::typebox::to_json_schema;
use dpi_tui::colors::TerminalColorMode;

const FIXTURE: &str = include_str!("fixtures/coding_agent_codemode_ext.json");

/// The docs path the recorded descriptions were built with.
const DOCS_PATH: &str = "<docs>/codemode.md";

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("the codemode extension fixture parses")
}

fn cases<'a>(data: &'a Value, group: &str) -> &'a [Value] {
    data[group]
        .as_array()
        .unwrap_or_else(|| panic!("fixture group {group} is a list"))
}

fn string(value: &Value, key: &str) -> String {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} is a string"))
        .to_owned()
}

/// The fixture's ordered encoding: `{"__entries": [[key, value], ...]}` is an object whose key order
/// matters, because `serde_json`'s object map is sorted in this workspace and a plain object would lose
/// it.
fn value_ordered(value: &Value) -> JsonValue {
    if let Some(entries) = value.get("__entries").and_then(Value::as_array) {
        let mut object = JsonObject::default();
        for entry in entries {
            object.insert(
                entry[0].as_str().expect("a key").to_owned(),
                value_ordered(&entry[1]),
            );
        }
        return JsonValue::Object(object);
    }
    JsonValue::from(value.clone())
}

fn object(value: &Value) -> JsonObject {
    match value_ordered(value) {
        JsonValue::Object(object) => object,
        _ => JsonObject::default(),
    }
}

/// A tool as the description reads it: what the model sees, and nothing else.
struct StubTool {
    name: String,
    description: String,
    parameters: JsonObject,
    output_schema: Option<JsonObject>,
}

impl StubTool {
    fn from_fixture(value: &Value) -> Self {
        Self {
            name: string(value, "name"),
            description: string(value, "description"),
            parameters: object(&value["parameters"]),
            output_schema: value
                .get("outputSchema")
                .filter(|schema| !schema.is_null())
                .map(object),
        }
    }

    fn plain(name: &str, description: &str) -> Self {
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
    async fn execute(&self, _execution: ToolExecution<'_>) -> Result<AgentToolResult, ToolFailure> {
        Ok(AgentToolResult::text("stub"))
    }
}

fn namespace_of(value: &Value) -> ToolNamespace {
    ToolNamespace {
        name: string(value, "name"),
        aliases: value["aliases"]
            .as_array()
            .map(|aliases| {
                aliases
                    .iter()
                    .map(|alias| alias.as_str().unwrap_or_default().to_owned())
                    .collect()
            })
            .unwrap_or_default(),
        description: value["description"].as_str().map(str::to_owned),
        instructions: value["instructions"].as_str().map(str::to_owned),
    }
}

#[test]
fn every_description_matches_the_original() {
    let data = fixture();
    for case in cases(&data, "descriptions") {
        let input = &case["input"];
        let tools: Vec<Arc<dyn AgentTool>> = input["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| Arc::new(StubTool::from_fixture(tool)) as Arc<dyn AgentTool>)
            .collect();
        let namespaces: BTreeMap<String, ToolNamespace> = input["namespaces"]
            .as_array()
            .expect("namespaces")
            .iter()
            .map(|pair| {
                (
                    pair[0].as_str().expect("a tool name").to_owned(),
                    namespace_of(&pair[1]),
                )
            })
            .collect();
        let guidelines: BTreeMap<String, Vec<String>> = input["guidelines"]
            .as_array()
            .expect("guidelines")
            .iter()
            .map(|pair| {
                (
                    pair[0].as_str().expect("a tool name").to_owned(),
                    pair[1]
                        .as_array()
                        .expect("guidelines")
                        .iter()
                        .map(|line| line.as_str().unwrap_or_default().to_owned())
                        .collect(),
                )
            })
            .collect();
        let deferred: BTreeSet<String> = input["deferred"]
            .as_array()
            .expect("deferred")
            .iter()
            .map(|name| name.as_str().unwrap_or_default().to_owned())
            .collect();
        let options = CodemodeDescriptionOptions {
            models: input["models"].as_bool().unwrap_or(false),
            namespaces: (!namespaces.is_empty()).then_some(namespaces),
            deferred: (!deferred.is_empty()).then_some(deferred),
            guidelines: (!guidelines.is_empty()).then_some(guidelines),
            inline_budget: input["inlineBudget"].as_f64(),
        };
        assert_eq!(
            create_codemode_description(&tools, &options, DOCS_PATH),
            string(case, "description"),
            "description / {} differs",
            string(case, "name")
        );
    }
}

#[test]
fn one_declaration_matches_the_original() {
    let data = fixture();
    let case = &data["declaration"];
    let tool = StubTool::from_fixture(&case["input"]);
    let guidelines: Vec<String> = case["guidelines"]
        .as_array()
        .expect("guidelines")
        .iter()
        .map(|line| line.as_str().unwrap_or_default().to_owned())
        .collect();
    let declaration = to_codemode_declaration(&tool, &guidelines);
    let expected = &case["expected"];
    assert_eq!(declaration.name, string(expected, "name"));
    assert_eq!(declaration.description, string(expected, "description"));
    // The declaration's schemas cross into `dpi-codemode` as `serde_json::Value`, whose object map is
    // sorted in this workspace, so property *order* inside a schema is not preserved by the port; see
    // the module note. The schema's content is what this compares.
    assert_eq!(
        sorted_json(&serde_json::Value::from(JsonValue::from(
            declaration.input_schema.clone()
        ))),
        sorted_json(&serde_json::Value::from(value_ordered(
            &expected["inputSchema"]
        )))
    );
    assert_eq!(
        sorted_json(&serde_json::Value::from(JsonValue::from(
            declaration.output_schema.clone()
        ))),
        sorted_json(&serde_json::Value::from(value_ordered(
            &expected["outputSchema"]
        )))
    );
    assert_eq!(declaration.name, declaration.identifier());
    assert_eq!(
        declaration.render_sample().trim(),
        dpi_codemode::render_tool_sample(
            &Declaration {
                name: string(expected, "name"),
                description: expected["description"].as_str().map(str::to_owned),
                input_schema: Some(serde_json::Value::from(value_ordered(
                    &expected["inputSchema"],
                ))),
                output_schema: Some(serde_json::Value::from(value_ordered(
                    &expected["outputSchema"],
                ))),
                signature: None,
            },
            None,
        )
    );
}

#[test]
fn the_tool_definition_matches_the_original() {
    let data = fixture();
    let expected = &data["toolDefinition"];
    let definition = create_codemode_tool_definition(CodemodeToolOptions::default(), DOCS_PATH);
    let definition = definition.definition();
    assert_eq!(definition.name, string(expected, "name"));
    assert_eq!(definition.label, string(expected, "label"));
    assert_eq!(
        definition.prompt_snippet.as_deref(),
        Some(string(expected, "promptSnippet").as_str())
    );
    assert_eq!(
        definition.prompt_guidelines,
        expected["promptGuidelines"]
            .as_array()
            .expect("guidelines")
            .iter()
            .map(|line| line.as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
    );
    assert_eq!(definition.exposure.as_str(), string(expected, "exposure"));
    let parameters = to_json_schema(&definition.parameters);
    assert_eq!(
        parameters
            .get("properties")
            .and_then(|properties| properties.get("code"))
            .and_then(|code| code.get("description"))
            .and_then(JsonValue::as_str),
        Some(string(expected, "schemaDescription").as_str())
    );
    assert_eq!(
        parameters.get("required").and_then(JsonValue::as_array),
        Some([JsonValue::String("code".to_owned())].as_slice()),
        "the script is required"
    );
    assert_eq!(
        sorted_json(&expected["parameters"]),
        sorted_json(&serde_json::Value::from(parameters))
    );
}

#[test]
fn the_reach_rules_match_the_original() {
    let data = fixture();
    for case in cases(&data, "reach") {
        let code = string(case, "code");
        let reach = get_script_reach(Some(&code));
        match &case["reach"] {
            Value::String(spelling) => {
                assert_eq!(spelling, "all");
                assert_eq!(reach, ToolReach::All, "script {code:?}");
            }
            Value::Array(words) => {
                let expected: Vec<String> = words
                    .iter()
                    .map(|word| word.as_str().unwrap_or_default().to_owned())
                    .collect();
                assert_eq!(reach, ToolReach::Words(expected), "script {code:?}");
            }
            other => panic!("unexpected reach {other}"),
        }
    }
}

/// The session a script's nested calls run through, mirroring the suite's fake context.
struct FakeSession {
    tools: Vec<Arc<dyn AgentTool>>,
}

#[async_trait::async_trait]
impl ExtensionHost for FakeSession {
    fn mode(&self) -> ExtensionMode {
        ExtensionMode::Tui
    }
    fn cwd(&self) -> &str {
        "/work"
    }
    fn is_idle(&self) -> bool {
        true
    }
    fn is_project_trusted(&self) -> bool {
        true
    }
}

#[async_trait::async_trait]
impl ExtensionToolContext for FakeSession {
    fn tools(&self) -> Vec<Arc<dyn AgentTool>> {
        self.tools.clone()
    }

    async fn execute_tool(
        &self,
        name: &str,
        arguments: JsonValue,
        _options: ExecuteToolOptions,
    ) -> AgentToolCallOutcome {
        AgentToolCallOutcome {
            result: AgentToolResult {
                content: vec![UserContentBlock::Text(dpi_ai_core::TextContent::new(
                    format!("{name} of {}", arguments.to_json_text()),
                ))],
                is_error: (name == "fail").then_some(true),
                ..AgentToolResult::default()
            },
            tool_call_id: format!("call/{name}"),
        }
    }
}

#[tokio::test]
async fn every_execution_matches_the_original() {
    let data = fixture();
    for case in cases(&data, "executions") {
        let session: Arc<dyn ExtensionToolContext> = Arc::new(FakeSession {
            tools: vec![
                Arc::new(StubTool::from_fixture(&serde_json::json!({
                    "name": "read",
                    "description": "Read a file",
                    "parameters": {
                        "type": "object",
                        "properties": { "path": { "type": "string" } },
                        "required": ["path"]
                    },
                    "outputSchema": null
                }))),
                Arc::new(StubTool::plain("fail", "Always fails")),
            ],
        });
        let result = execute_codemode(
            "call",
            &CodemodeToolInput {
                code: string(case, "code"),
            },
            None,
            None,
            Some(session),
            &CodemodeToolOptions::default(),
        )
        .await;
        assert_eq!(
            normalize(&result),
            normalized_fixture(&case["expected"]),
            "execution / {} differs",
            string(case, "name")
        );
    }
}

/// A result with the machine-dependent numbers replaced, as the fixture records it.
fn normalize(result: &AgentToolResult) -> Value {
    let content: Vec<Value> = result
        .content
        .iter()
        .map(|block| match block {
            UserContentBlock::Text(text) => serde_json::json!({
                "type": "text",
                "text": normalize_wall_time(&text.text),
            }),
            UserContentBlock::Image(ImageContent {
                data, mime_type, ..
            }) => serde_json::json!({
                "type": "image",
                "data": data,
                "mimeType": mime_type,
            }),
        })
        .collect();
    let mut details = result
        .details
        .as_ref()
        .map(|details| Value::from(details.clone()))
        .unwrap_or(Value::Null);
    if let Some(calls) = details.get_mut("calls").and_then(Value::as_array_mut) {
        for call in calls {
            if let Some(object) = call.as_object_mut() {
                object.remove("durationMs");
            }
        }
    }
    let mut object = serde_json::Map::new();
    object.insert("content".to_owned(), Value::Array(content));
    object.insert("details".to_owned(), details);
    if result.is_error == Some(true) {
        object.insert("isError".to_owned(), Value::Bool(true));
    }
    if let Some(usage) = result.usage.as_ref() {
        let usage = serde_json::to_value(usage).expect("a usage block is JSON");
        object.insert("usage".to_owned(), usage);
    }
    Value::Object(object)
}

/// The fixture's expected result in the shape [`normalize`] produces.
fn normalized_fixture(expected: &Value) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("content".to_owned(), expected["content"].clone());
    object.insert(
        "details".to_owned(),
        expected.get("details").cloned().unwrap_or(Value::Null),
    );
    if expected.get("isError").and_then(Value::as_bool) == Some(true) {
        object.insert("isError".to_owned(), Value::Bool(true));
    }
    if let Some(usage) = expected.get("usage") {
        object.insert("usage".to_owned(), usage.clone());
    }
    Value::Object(object)
}

/// `Wall time <n> seconds` in place of each side's measured wall time.
fn normalize_wall_time(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(index) = rest.find("Wall time ") {
        out.push_str(&rest[..index]);
        let after = &rest[index + "Wall time ".len()..];
        match after.find(" seconds") {
            Some(end) => {
                out.push_str("Wall time <n>");
                rest = &after[end..];
            }
            None => {
                rest = &rest[index..];
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

#[test]
fn the_renderer_lines_match_the_original() {
    let data = fixture();
    let theme: &'static Theme = Box::leak(Box::new(fixture_theme(&data)));
    let capabilities = TerminalCapabilities {
        images: None,
        true_color: true,
        hyperlinks: false,
    };
    for case in cases(&data, "renderer") {
        let result = result_from_fixture(&case["result"]);
        let options = ToolRenderResultOptions {
            expanded: case["options"]["expanded"].as_bool().unwrap_or(false),
            is_partial: case["options"]["isPartial"].as_bool().unwrap_or(false),
        };
        let context = ToolRenderContext {
            arguments: JsonValue::Null,
            tool_call_id: "call".to_owned(),
            cwd: "/work".to_owned(),
            execution_started: true,
            args_complete: true,
            is_partial: options.is_partial,
            expanded: options.expanded,
            show_images: false,
            is_error: case["isError"].as_bool().unwrap_or(false),
            duration_ms: None,
            output_pad: 0,
        };
        let renderers = CodemodeRenderers::new();
        for expected in case["expected"].as_array().expect("widths") {
            let width = expected["width"].as_u64().expect("a width") as usize;
            let lines = renderers.render_result_at_width(
                &result,
                options,
                &context,
                width,
                RenderEnv {
                    theme,
                    capabilities,
                },
            );
            let actual: Vec<&str> = lines.iter().map(|line| line.trim_end()).collect();
            let wanted: Vec<&str> = expected["lines"]
                .as_array()
                .expect("lines")
                .iter()
                .map(|line| line.as_str().unwrap_or_default().trim_end())
                .collect();
            assert_eq!(
                actual,
                wanted,
                "renderer / {} at width {width} differs",
                string(case, "name")
            );
        }
    }
}

/// The result the fixture's renderer case feeds in.
fn result_from_fixture(value: &Value) -> AgentToolResult {
    let content: Vec<UserContentBlock> = value["content"]
        .as_array()
        .expect("content")
        .iter()
        .map(|block| UserContentBlock::Text(dpi_ai_core::TextContent::new(string(block, "text"))))
        .collect();
    AgentToolResult {
        content,
        details: Some(JsonValue::from(value["details"].clone())),
        is_error: value.get("isError").and_then(Value::as_bool).map(|_| true),
        ..AgentToolResult::default()
    }
}

/// A JSON value with object keys sorted, so a comparison does not depend on key order; a schema's own
/// key order belongs to `typebox.rs`, which has its own oracle.
fn sorted_json(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut sorted = serde_json::Map::new();
            for (key, value) in object {
                sorted.insert(key.clone(), sorted_json(value));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted_json).collect()),
        other => other.clone(),
    }
}

/// The fixture's theme: every token a literal colour, so no case reads the terminal.
fn fixture_theme(data: &Value) -> Theme {
    let mut colors = JsonObject::default();
    for (name, value) in data["themeColors"].as_object().expect("themeColors").iter() {
        colors.insert(name, JsonValue::from(value.clone()));
    }
    let mut document = JsonObject::default();
    document.insert("colors", JsonValue::Object(colors));
    Theme::from_json(
        None,
        None,
        TerminalColorMode::Truecolor,
        &JsonValue::Object(document),
        &[],
    )
}
