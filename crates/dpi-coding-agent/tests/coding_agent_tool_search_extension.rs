// The oracle: the `tool_search` extension against the original's recorded answers.
//
// `tools/suites/coding_agent_tool_search.mjs` imports the real `extensions/tool-search/tool.ts` and
// records four things:
//
//   * `tokenize` - the tokenizer over identifiers, camelCase, acronyms, stop words and one non-ASCII
//     sentence.
//   * `documents` - `createToolSearchDocument` for five tools, one of which resolves a local `$ref`.
//   * `ranking` - `Bm25Ranker.rank` over those documents for eight queries, including an empty one and a
//     limit of zero. Scores are compared with a 1e-9 tolerance because `Math.log` and `f64::ln` are
//     different libms; the order is compared exactly.
//   * `definition` and `search` - the tool's metadata, and what four calls answer: the text the model
//     reads, the tools they load, and the active set they leave behind.
//
// The ranking is the reason this file exists: every rule the original documents (coverage before score,
// a name match outweighing any number of description mentions, the local-name bonus, an exact-name query
// first) is a decision a plausible port gets wrong, and a recorded ranking says so without a reviewer
// having to re-derive it.

use std::sync::{Arc, Mutex};

use dpi_agent::{AgentTool, ToolExecution};
use dpi_ai_core::{JsonObject, JsonValue};
use serde_json::Value;

use dpi_coding_agent::CancelToken;
use dpi_coding_agent::core::agent_session::tools::ToolExposure;
use dpi_coding_agent::extensions::tool_definition::ToolNamespace;
use dpi_coding_agent::extensions::tool_search::tool::{
    Bm25Ranker, DEFAULT_TOOL_SEARCH_LIMIT, TOOL_SEARCH_DESCRIPTION, ToolRanker, ToolSearchDocument,
    ToolSearchHost, ToolSearchToolInfo, ToolSearchToolOptions, create_tool_search_document,
    create_tool_search_tool_definition, tokenize,
};

const FIXTURE: &str = include_str!("fixtures/coding_agent_tool_search.json");

/// Scores are compared with this tolerance: same arithmetic, different libm for `ln`.
const SCORE_EPSILON: f64 = 1e-9;

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("the tool search fixture parses")
}

fn group<'a>(data: &'a Value, name: &str) -> &'a Value {
    &data["toolSearch"][name]
}

fn list<'a>(data: &'a Value, name: &str) -> &'a [Value] {
    group(data, name)
        .as_array()
        .unwrap_or_else(|| panic!("toolSearch.{name} is a list"))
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

fn namespace_of(value: &Value) -> Option<ToolNamespace> {
    if value.is_null() {
        return None;
    }
    Some(ToolNamespace {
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
    })
}

/// The document the fixture recorded for one tool.
fn document_of(case: &Value) -> ToolSearchDocument {
    let tool = &case["tool"];
    create_tool_search_document(
        &string(tool, "name"),
        &string(tool, "description"),
        &object(&tool["parameters"]),
        namespace_of(&case["namespace"]).as_ref(),
    )
}

#[test]
fn the_tokenizer_matches_the_original() {
    let data = fixture();
    for case in list(&data, "tokenize") {
        let text = string(case, "text");
        let expected: Vec<String> = case["tokens"]
            .as_array()
            .expect("tokens")
            .iter()
            .map(|token| token.as_str().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(tokenize(&text), expected, "tokenize({text:?})");
    }
}

#[test]
fn every_documented_text_matches_the_original() {
    let data = fixture();
    for case in list(&data, "documents") {
        let document = document_of(case);
        let expected = &case["document"];
        assert_eq!(document.name, string(expected, "name"));
        assert_eq!(document.text, string(expected, "text"));
        assert_eq!(
            document.namespace_text,
            expected["namespaceText"].as_str().unwrap_or_default()
        );
    }
}

#[test]
fn every_ranking_matches_the_original() {
    let data = fixture();
    let documents: Vec<ToolSearchDocument> =
        list(&data, "documents").iter().map(document_of).collect();
    let ranker = Bm25Ranker::with_defaults();
    for case in list(&data, "ranking") {
        let query = string(case, "query");
        let limit = case["limit"].as_u64().expect("a limit") as usize;
        let matches = ranker.rank(&query, &documents, limit);
        let expected = case["matches"].as_array().expect("matches");
        assert_eq!(
            matches.len(),
            expected.len(),
            "ranking({query:?}) returned {} matches, expected {}",
            matches.len(),
            expected.len()
        );
        for (actual, expected) in matches.iter().zip(expected) {
            assert_eq!(
                actual.name,
                string(expected, "name"),
                "ranking({query:?}) order"
            );
            let score = expected["score"].as_f64().expect("a score");
            assert!(
                (actual.score - score).abs() < SCORE_EPSILON,
                "ranking({query:?}) / {}: score {} vs {score}",
                actual.name,
                actual.score
            );
        }
    }
}

#[test]
fn the_definition_matches_the_original() {
    let data = fixture();
    let expected = group(&data, "definition");
    let definition = create_tool_search_tool_definition(ToolSearchToolOptions::default());
    let definition = definition.definition();
    assert_eq!(definition.name, string(expected, "name"));
    assert_eq!(definition.label, string(expected, "label"));
    assert_eq!(definition.description, string(expected, "description"));
    assert_eq!(definition.description, TOOL_SEARCH_DESCRIPTION);
    assert_eq!(
        definition.prompt_snippet.as_deref(),
        Some(string(expected, "promptSnippet").as_str())
    );
    assert_eq!(definition.exposure.as_str(), string(expected, "exposure"));
    // A schema's own key order belongs to `typebox.rs`, which has its own oracle; what this module
    // decides is the schema's content.
    assert_eq!(
        sorted_json(&expected["parameters"]),
        sorted_json(&serde_json::Value::from(
            dpi_coding_agent::typebox::to_json_schema(&definition.parameters)
        ))
    );
    assert_eq!(
        definition.default_active,
        expected["defaultActive"].as_bool(),
        "the definition states no default; `create_tool_search_extension` supplies `false`"
    );
    assert_eq!(
        expected["defaultLimit"]
            .as_u64()
            .map(|limit| limit as usize),
        Some(DEFAULT_TOOL_SEARCH_LIMIT)
    );
    assert_eq!(
        definition
            .reaches_tools
            .as_ref()
            .map(|reaches| reaches(&JsonObject::default())),
        Some(dpi_coding_agent::extensions::tool_definition::ToolReach::All),
        "a query can match any tool that is not declared yet"
    );
}

/// A session whose tools are the fixture's, and whose active set the search changes.
struct FakeTools {
    tools: Vec<ToolSearchToolInfo>,
    active: Mutex<Vec<String>>,
}

impl ToolSearchHost for FakeTools {
    fn all_tools(&self) -> Vec<ToolSearchToolInfo> {
        self.tools.clone()
    }
    fn active_tools(&self) -> Vec<String> {
        self.active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
    fn set_active_tools(&self, names: Vec<String>) {
        *self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = names;
    }
}

fn tool_info(tool: &Value, exposure: &str, namespace: Option<Value>) -> ToolSearchToolInfo {
    ToolSearchToolInfo {
        name: string(tool, "name"),
        description: string(tool, "description"),
        parameters: object(&tool["parameters"]),
        exposure: ToolExposure::parse(exposure).expect("a known exposure"),
        namespace: namespace.as_ref().and_then(namespace_of),
    }
}

#[tokio::test]
async fn every_search_matches_the_original() {
    let data = fixture();
    let documents = list(&data, "documents");
    let namespace = documents[1]["namespace"].clone();
    // The suite's session: `read` is declared, `screenshot` is deferred, and the two MCP tools are
    // searchable — `mcp__issues__create` through codemode exposure, `mcp__docs__search` through deferred.
    let tools = vec![
        tool_info(&documents[0]["tool"], "direct", None),
        tool_info(&documents[1]["tool"], "deferred", Some(namespace.clone())),
        tool_info(&documents[2]["tool"], "codemode", Some(namespace)),
        tool_info(&documents[3]["tool"], "deferred", None),
    ];
    for case in list(&data, "search") {
        let host = Arc::new(FakeTools {
            tools: tools.clone(),
            active: Mutex::new(vec!["read".to_owned()]),
        });
        let tool: Arc<dyn AgentTool> = create_tool_search_tool_definition(ToolSearchToolOptions {
            tools: Some(Arc::clone(&host) as Arc<dyn ToolSearchHost>),
        })
        .into_agent_tool();
        let arguments = JsonValue::from(case["input"]["params"].clone());
        let outcome = tool
            .execute(ToolExecution {
                tool_call_id: "call",
                arguments,
                signal: CancelToken::new(),
                on_update: None,
            })
            .await;
        let expected: Value =
            serde_json::from_str(&string(case, "expected")).expect("the recorded answer is JSON");
        match outcome {
            Ok(result) => {
                assert_eq!(
                    expected["ok"],
                    Value::Bool(true),
                    "case {} expected a failure",
                    string(case, "name")
                );
                assert_eq!(
                    Value::from(JsonValue::from(result.text_content())),
                    expected["value"]["text"],
                    "case {} text",
                    string(case, "name")
                );
                let details = result
                    .details
                    .as_ref()
                    .map(|details| Value::from(details.clone()))
                    .unwrap_or(Value::Null);
                assert_eq!(
                    details,
                    expected["value"]["details"],
                    "case {} details",
                    string(case, "name")
                );
                let activated: Vec<Value> =
                    host.active_tools().into_iter().map(Value::String).collect();
                assert_eq!(
                    Value::Array(activated),
                    expected["value"]["activated"],
                    "case {} activated set",
                    string(case, "name")
                );
            }
            Err(failure) => {
                assert_eq!(
                    expected["ok"],
                    Value::Bool(false),
                    "case {} expected a result",
                    string(case, "name")
                );
                assert_eq!(
                    Value::String(failure.message.clone()),
                    expected["error"],
                    "case {} failure",
                    string(case, "name")
                );
            }
        }
    }
}

/// A JSON value with object keys sorted, so a comparison does not depend on key order.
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

/// `create_tool_search_document`'s schema walk, kept in the same spelling the fixture records.
#[test]
fn a_ref_target_contributes_its_description() {
    let data = fixture();
    let case = list(&data, "documents")
        .iter()
        .find(|case| string(&case["tool"], "name") == "mcp__issues__create")
        .expect("the ref case");
    let document = document_of(case);
    assert!(
        document.text.contains("text"),
        "the $defs body's property contributes its name: {}",
        document.text
    );
}
