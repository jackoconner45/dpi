// The oracle: this crate's JSON event projection, diagnostic renderer, compaction helpers and dpi-ai
// schemas against the original's.
//
// Every expectation in `tests/fixtures/coding_agent_events.json` was recorded by
// `tools/suites/coding_agent_events.mjs`, which imports the real TypeScript. Nothing here was
// written by hand.
//
// What makes the comparison fair rather than convenient:
//
//   * **The projected events are compared as text.** The fixture holds `JSON.stringify(toJsonEvent(
//     event))`, and the port writes `to_json_event(...)?.to_json_text()`. A difference in member
//     order, an `undefined` member written as `null`, or a number spelled `3.0` instead of `3` is
//     therefore a failure, which is what a consumer parsing the line would see.
//   * **Every `AssistantMessageEvent` kind is a case**, so "drop `partial`, keep `usage`" is
//     compared for each variant rather than once.
//   * **The two throwing inputs are cases too.** The fixture records the original's exception
//     message; the port has to produce the same text from [`JsonEventError`].
//   * **The rendered diagnostics cover both colour levels.** Chalk at level 0 is what a pipe gets
//     and level 1 is what a terminal gets, so the escape sequences are compared, not assumed.
//   * **The compaction cases include an astral character at the truncation cut**, which is where a
//     byte or `char` count would diverge from JavaScript's UTF-16 count.

use std::path::Path;

use dpi_agent::{AgentEvent, AgentMessage};
use dpi_ai_core::{AssistantMessageEvent, JsonValue};
use dpi_coding_agent::core::compaction::utils::{
    compute_file_lists, create_file_ops, extract_file_ops_from_message, format_file_operations,
    serialize_conversation,
};
use dpi_coding_agent::dpi_ai_schemas::{
    model_cost_schema, model_input_limits_schema, model_input_modality_schema,
    model_prompt_cache_schema, model_thinking_level_schema, partial_model_cost_schema,
    thinking_level_map_schema,
};
use dpi_coding_agent::modes::diagnostics_stderr::{
    ColorSupport, RuntimeDiagnostic, RuntimeDiagnosticKind, format_diagnostic,
};
use dpi_coding_agent::modes::json_event::to_json_event;
use serde_json::Value;

/// The fixture, parsed as `serde_json` because the test compares text, not the crate's own types.
fn fixture() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_events.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_events to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// A string member of a fixture object.
fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{key} is a string"))
}

/// The cases of one fixture group, by name.
fn cases<'a>(fixture: &'a Value, group: &str) -> &'a Vec<Value> {
    fixture
        .get(group)
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{group} is an array"))
}

/// Rebuilds an `AgentEvent` from the fixture's recorded event.
///
/// `serde` cannot do it: `AgentEvent` has no `Serialize`/`Deserialize` of its own (it is the loop's
/// event, not a wire type), so the test dispatches on `type` and parses the members it reads. Every
/// member that a case's projection depends on is rebuilt; `args` and `result` are parsed as the open
/// JSON values they are.
fn agent_event(case: &Value) -> AgentEvent {
    let event = &case["event"];
    match text(event, "type") {
        "agent_start" => AgentEvent::AgentStart,
        "agent_end" => AgentEvent::AgentEnd {
            messages: event
                .get("messages")
                .and_then(Value::as_array)
                .expect("messages is an array")
                .iter()
                .map(agent_message)
                .collect(),
        },
        "turn_start" => AgentEvent::TurnStart,
        "turn_end" => AgentEvent::TurnEnd {
            message: agent_message(&event["message"]),
            tool_results: event["toolResults"]
                .as_array()
                .expect("toolResults is an array")
                .iter()
                .map(|result| serde_json::from_value(result.clone()).expect("a tool result parses"))
                .collect(),
        },
        "message_start" => AgentEvent::MessageStart {
            message: agent_message(&event["message"]),
        },
        "message_update" => AgentEvent::MessageUpdate {
            message: agent_message(&event["message"]),
            assistant_message_event: assistant_message_event(&event["assistantMessageEvent"]),
        },
        "message_end" => AgentEvent::MessageEnd {
            message: agent_message(&event["message"]),
        },
        "tool_execution_start" => AgentEvent::ToolExecutionStart {
            tool_call_id: text(event, "toolCallId").to_owned(),
            tool_name: text(event, "toolName").to_owned(),
            args: JsonValue::parse(text(case, "argsJson")).expect("args is JSON"),
        },
        "tool_execution_update" => AgentEvent::ToolExecutionUpdate {
            tool_call_id: text(event, "toolCallId").to_owned(),
            tool_name: text(event, "toolName").to_owned(),
            args: JsonValue::parse(text(case, "argsJson")).expect("args is JSON"),
            partial_result: serde_json::from_value(event["partialResult"].clone())
                .expect("a partial result parses"),
        },
        "tool_execution_end" => AgentEvent::ToolExecutionEnd {
            tool_call_id: text(event, "toolCallId").to_owned(),
            tool_name: text(event, "toolName").to_owned(),
            result: serde_json::from_value(event["result"].clone()).expect("a result parses"),
            is_error: event["isError"].as_bool().expect("isError is a bool"),
            duration_ms: event
                .get("durationMs")
                .and_then(Value::as_f64)
                .map(dpi_ai_core::JsNumber::new),
        },
        other => panic!("unexpected event type {other}"),
    }
}

/// Rebuilds one assistant stream event, which `dpi_ai_core` already deserialises.
fn assistant_message_event(event: &Value) -> AssistantMessageEvent {
    serde_json::from_value(event.clone()).expect("an assistant message event parses")
}

/// Rebuilds a transcript entry: a `Message` through serde, a custom role through its payload.
fn agent_message(message: &Value) -> AgentMessage {
    match text(message, "role") {
        "system" | "user" | "assistant" | "toolResult" => {
            serde_json::from_value(message.clone()).expect("a message parses")
        }
        other => panic!("unexpected role {other}; the suite records only the four LLM roles"),
    }
}

#[test]
fn every_event_projects_to_the_original_wire_object() {
    let fixture = fixture();
    let mut projected = 0usize;
    let mut threw = 0usize;
    for case in cases(&fixture, "events") {
        let name = text(case, "name");
        let event = agent_event(case);
        match case.get("projected") {
            Some(_) => {
                let actual = to_json_event(&event)
                    .unwrap_or_else(|error| panic!("{name} must project: {error}"))
                    .to_json_text();
                assert_eq!(actual, text(case, "projected"), "the projection for {name}");
                projected += 1;
            }
            None => {
                let expected = text(case, "threw");
                let error =
                    to_json_event(&event).expect_err(&format!("{name} must refuse to project"));
                assert_eq!(error.to_string(), expected, "the error text for {name}");
                threw += 1;
            }
        }
    }
    // Regression to a vacuous suite: the fixture has to hold both outcomes.
    assert!(projected >= 20, "only {projected} cases projected");
    assert_eq!(threw, 2, "the suite records both throwing inputs");
}

#[test]
fn an_update_never_carries_the_message_or_a_cumulative_snapshot() {
    let fixture = fixture();
    for case in cases(&fixture, "events") {
        if text(case, "kind") != "message_update" {
            continue;
        }
        let name = text(case, "name");
        let Some(expected) = case.get("projected") else {
            continue;
        };
        let recorded: Value =
            serde_json::from_str(expected.as_str().expect("the projection is text"))
                .expect("the projection is JSON");
        // Regression #7290 and #7911: the message and every `partial` are gone, `usage` is kept.
        assert!(
            recorded.get("message").is_none(),
            "{name} carries a message"
        );
        assert!(
            recorded.get("usage").is_some(),
            "{name} dropped the cumulative usage"
        );
        assert!(
            recorded["assistantMessageEvent"].get("partial").is_none(),
            "{name} carries a partial snapshot"
        );
        // And the port writes the same three members in the same order.
        let actual: Value = serde_json::from_str(
            &to_json_event(&agent_event(case))
                .expect("the case projects")
                .to_json_text(),
        )
        .expect("the projection is JSON");
        let actual_keys: Vec<&String> = actual.as_object().expect("an object").keys().collect();
        let expected_keys: Vec<&String> = recorded.as_object().expect("an object").keys().collect();
        assert_eq!(actual_keys, expected_keys, "the member order for {name}");
    }
}

#[test]
fn a_diagnostic_renders_the_line_console_error_receives() {
    let fixture = fixture();
    let mut plain = 0usize;
    let mut colored = 0usize;
    for case in cases(&fixture, "diagnostics") {
        let kind = match text(case, "type") {
            "info" => RuntimeDiagnosticKind::Info,
            "warning" => RuntimeDiagnosticKind::Warning,
            "error" => RuntimeDiagnosticKind::Error,
            other => panic!("unexpected severity {other}"),
        };
        let diagnostic = RuntimeDiagnostic {
            kind,
            message: text(case, "message").to_owned(),
        };
        assert_eq!(
            format_diagnostic(&diagnostic, ColorSupport::None),
            text(case, "plain"),
            "the colourless line for {}",
            text(case, "type")
        );
        assert_eq!(
            format_diagnostic(&diagnostic, ColorSupport::Ansi),
            text(case, "colored"),
            "the coloured line for {}",
            text(case, "type")
        );
        plain += 1;
        colored += 1;
    }
    assert_eq!(plain, 3, "every severity is recorded");
    assert_eq!(
        colored, 3,
        "every severity is recorded in both colour modes"
    );
}

#[test]
fn file_operations_collect_and_render_as_the_original_does() {
    let fixture = fixture();
    for case in cases(&fixture, "fileOps") {
        let name = text(case, "name");
        let mut ops = create_file_ops();
        for message in case["messages"].as_array().expect("messages is an array") {
            if text(message, "role") == "toolResult" || text(message, "role") == "assistant" {
                extract_file_ops_from_message(
                    &serde_json::from_value::<dpi_ai_core::Message>(message.clone())
                        .expect("a message parses"),
                    &mut ops,
                );
            }
        }
        let recorded = case["ops"].as_object().expect("ops is an object");
        for (member, actual) in [
            ("read", &ops.read),
            ("written", &ops.written),
            ("edited", &ops.edited),
        ] {
            let expected: Vec<String> = recorded[member]
                .as_array()
                .expect("a set is an array")
                .iter()
                .map(|entry| entry.as_str().expect("a path").to_owned())
                .collect();
            let mut actual: Vec<String> = actual.iter().cloned().collect();
            actual.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
            assert_eq!(actual, expected, "the {member} set for {name}");
        }
        let lists = compute_file_lists(&ops);
        assert_eq!(
            lists.read_files,
            string_list(&case["readFiles"]),
            "the read list for {name}"
        );
        assert_eq!(
            lists.modified_files,
            string_list(&case["modifiedFiles"]),
            "the modified list for {name}"
        );
        assert_eq!(
            format_file_operations(&lists.read_files, &lists.modified_files),
            text(case, "formatted"),
            "the rendered tags for {name}"
        );
    }
}

#[test]
fn a_conversation_serializes_as_the_original_does() {
    let fixture = fixture();
    for case in cases(&fixture, "conversations") {
        let messages: Vec<dpi_ai_core::Message> = case["messages"]
            .as_array()
            .expect("messages is an array")
            .iter()
            .map(|message| serde_json::from_value(message.clone()).expect("a message parses"))
            .collect();
        assert_eq!(
            serialize_conversation(&messages),
            text(case, "serialized"),
            "the serialization for {}",
            text(case, "name")
        );
    }
}

#[test]
fn the_summarization_prompt_is_the_originals() {
    let fixture = fixture();
    assert_eq!(
        dpi_coding_agent::core::compaction::utils::SUMMARIZATION_SYSTEM_PROMPT,
        text(&fixture, "summarizationSystemPrompt")
    );
}

#[test]
fn every_schema_is_byte_identical_to_the_originals() {
    let fixture = fixture();
    let schemas = &fixture["schemas"];
    let ported: [(&str, dpi_coding_agent::typebox::Schema); 7] = [
        ("ModelCostSchema", model_cost_schema()),
        ("PartialModelCostSchema", partial_model_cost_schema()),
        ("ModelInputLimitsSchema", model_input_limits_schema()),
        ("ModelInputModalitySchema", model_input_modality_schema()),
        ("ModelPromptCacheSchema", model_prompt_cache_schema()),
        ("ModelThinkingLevelSchema", model_thinking_level_schema()),
        ("ThinkingLevelMapSchema", thinking_level_map_schema()),
    ];
    for (name, schema) in ported {
        assert_eq!(
            dpi_coding_agent::dpi_ai_schemas::to_json_schema(&schema).to_json_text(),
            text(schemas, name),
            "the {name} text"
        );
    }
    // The compat schema is compared by shape, for the reason the suite states: the original is
    // `dpi-ai`'s 742-line superset and this crate models that subtree as an open `JsonObject`
    // (`dpi_ai_schemas` module docs). What must hold is that both are open objects.
    let compat = dpi_coding_agent::dpi_ai_schemas::to_json_schema(
        &dpi_coding_agent::dpi_ai_schemas::provider_compat_schema(),
    );
    assert_eq!(
        compat.get("type").and_then(JsonValue::as_str),
        Some("object")
    );
    assert_eq!(
        compat
            .get("additionalProperties")
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        text(schemas, "ProviderCompatSchema"),
        r#"{"type":"object","additionalProperties":true}"#
    );
}

#[test]
fn every_schema_accepts_and_refuses_the_same_documents() {
    let fixture = fixture();
    let schemas = [
        ("ModelCostSchema", model_cost_schema()),
        ("PartialModelCostSchema", partial_model_cost_schema()),
        ("ModelInputLimitsSchema", model_input_limits_schema()),
        ("ModelInputModalitySchema", model_input_modality_schema()),
        ("ModelPromptCacheSchema", model_prompt_cache_schema()),
        ("ModelThinkingLevelSchema", model_thinking_level_schema()),
        ("ThinkingLevelMapSchema", thinking_level_map_schema()),
    ];
    let mut valid = 0usize;
    let mut invalid = 0usize;
    for case in cases(&fixture, "schemaCases") {
        let name = text(case, "schema");
        let schema = schemas
            .iter()
            .find(|(candidate, _)| *candidate == name)
            .map(|(_, schema)| schema)
            .unwrap_or_else(|| panic!("no ported schema called {name}"));
        let document = JsonValue::parse(text(case, "json")).expect("the case is JSON");
        let expected = case["valid"].as_bool().expect("valid is a bool");
        assert_eq!(
            dpi_coding_agent::dpi_ai_schemas::check(schema, &document),
            expected,
            "{name} on {}",
            text(case, "json")
        );
        if expected {
            valid += 1;
        } else {
            invalid += 1;
        }
    }
    // Both verdicts have to be represented, or the comparison proves only that a schema accepts
    // everything.
    assert!(valid >= 10, "only {valid} accepted documents");
    assert!(invalid >= 10, "only {invalid} refused documents");
}

/// A fixture member that is a list of strings.
fn string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("a list is an array")
        .iter()
        .map(|entry| entry.as_str().expect("a list entry is a string").to_owned())
        .collect()
}
