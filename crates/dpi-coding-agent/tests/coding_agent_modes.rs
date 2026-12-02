// The session events' wire projection, against the original's own output.
//
// Every case in `tests/fixtures/coding_agent_modes.json` was recorded by
// `tools/suites/coding_agent_modes.mjs`, which imports the real `toJsonEvent` from
// `modes/json-event.ts`. The comparison is on text: member order, an omitted `undefined` and the
// spelling of a number are all things a consumer of the JSON line sees.
//
// One case is adapted, and says so where it is read: `entry_appended` carries the whole `SessionEntry`
// in the original, while this crate's event carries only its id. The port writes `entryId` rather than
// inventing an entry it does not hold. The fixture stays the original's bytes; the expectation for
// that one case is built from the recorded id.

use std::path::Path;

use dpi_agent::AgentEvent;
use dpi_ai_core::{JsonValue, Usage};
use dpi_coding_agent::core::agent_session::config::CompactionReason;
use dpi_coding_agent::core::agent_session::events::{
    AgentEndEvent, AgentSessionEvent, CompactionResult, SummarizationSource,
};
use dpi_coding_agent::modes::json_event::{to_json_event, to_json_session_event};
use serde_json::Value;

fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_modes.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_modes to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{key} is a string"))
}

fn cases<'a>(fixture: &'a Value, group: &str) -> &'a Vec<Value> {
    fixture
        .get(group)
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{group} is an array"))
}

fn number(value: &Value, key: &str) -> dpi_ai_core::JsNumber {
    dpi_ai_core::JsNumber::new(
        value
            .get(key)
            .and_then(Value::as_f64)
            .unwrap_or_else(|| panic!("{key} is a number")),
    )
}

fn count(value: &Value, key: &str) -> u32 {
    let integer = value
        .get(key)
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("{key} is an integer"));
    u32::try_from(integer).unwrap_or_else(|_| panic!("{key} fits in u32"))
}

fn agent_message(message: &Value) -> dpi_agent::AgentMessage {
    serde_json::from_value(message.clone()).expect("a message parses")
}

fn agent_event(event: &Value) -> AgentEvent {
    match text(event, "type") {
        "agent_start" => AgentEvent::AgentStart,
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
            assistant_message_event: serde_json::from_value(event["assistantMessageEvent"].clone())
                .expect("an assistant message event parses"),
        },
        "message_end" => AgentEvent::MessageEnd {
            message: agent_message(&event["message"]),
        },
        "tool_execution_start" => AgentEvent::ToolExecutionStart {
            tool_call_id: text(event, "toolCallId").to_owned(),
            tool_name: text(event, "toolName").to_owned(),
            args: JsonValue::parse(&event["args"].to_string()).expect("args is JSON"),
        },
        "tool_execution_update" => AgentEvent::ToolExecutionUpdate {
            tool_call_id: text(event, "toolCallId").to_owned(),
            tool_name: text(event, "toolName").to_owned(),
            args: JsonValue::parse(&event["args"].to_string()).expect("args is JSON"),
            partial_result: serde_json::from_value(event["partialResult"].clone())
                .expect("a partial result parses"),
        },
        "tool_execution_end" => AgentEvent::ToolExecutionEnd {
            tool_call_id: text(event, "toolCallId").to_owned(),
            tool_name: text(event, "toolName").to_owned(),
            result: serde_json::from_value(event["result"].clone()).expect("a result parses"),
            is_error: event["isError"].as_bool().expect("isError is a bool"),
            duration_ms: event.get("durationMs").map(|_| number(event, "durationMs")),
        },
        other => panic!("unexpected agent event type {other}"),
    }
}

fn compaction_reason(value: &str) -> CompactionReason {
    match value {
        "manual" => CompactionReason::Manual,
        "threshold" => CompactionReason::Threshold,
        "overflow" => CompactionReason::Overflow,
        other => panic!("unexpected compaction reason {other}"),
    }
}

fn compaction_result(value: &Value) -> CompactionResult {
    CompactionResult {
        summary: text(value, "summary").to_owned(),
        first_kept_entry_id: text(value, "firstKeptEntryId").to_owned(),
        tokens_before: number(value, "tokensBefore").get(),
        estimated_tokens_after: number(value, "estimatedTokensAfter").get(),
        usage: value
            .get("usage")
            .map(|usage| serde_json::from_value::<Usage>(usage.clone()).expect("usage parses")),
        details: value
            .get("details")
            .map(|details| JsonValue::parse(&details.to_string()).expect("details is JSON")),
    }
}

fn session_event(case: &Value) -> AgentSessionEvent {
    let event = &case["event"];
    match text(event, "type") {
        "agent_end" => AgentSessionEvent::AgentEnd(AgentEndEvent {
            messages: event["messages"]
                .as_array()
                .expect("messages is an array")
                .iter()
                .map(agent_message)
                .collect(),
            will_retry: event["willRetry"].as_bool().unwrap_or(false),
        }),
        "agent_settled" => AgentSessionEvent::AgentSettled {
            aborted: event["aborted"].as_bool().expect("aborted is a bool"),
        },
        "queue_update" => AgentSessionEvent::QueueUpdate {
            steering: event["steering"]
                .as_array()
                .expect("steering is an array")
                .iter()
                .map(|entry| entry.as_str().expect("a string").to_owned())
                .collect(),
            follow_up: event["followUp"]
                .as_array()
                .expect("followUp is an array")
                .iter()
                .map(|entry| entry.as_str().expect("a string").to_owned())
                .collect(),
        },
        "compaction_start" => AgentSessionEvent::CompactionStart {
            reason: compaction_reason(text(event, "reason")),
        },
        "entry_appended" => AgentSessionEvent::EntryAppended {
            entry_id: text(&event["entry"], "id").to_owned(),
        },
        "session_info_changed" => AgentSessionEvent::SessionInfoChanged {
            name: event.get("name").and_then(Value::as_str).map(str::to_owned),
        },
        "thinking_level_changed" => AgentSessionEvent::ThinkingLevelChanged {
            level: serde_json::from_value(event["level"].clone()).expect("a thinking level parses"),
        },
        "compaction_end" => AgentSessionEvent::CompactionEnd {
            reason: compaction_reason(text(event, "reason")),
            result: event.get("result").map(compaction_result),
            aborted: event["aborted"].as_bool().expect("aborted is a bool"),
            will_retry: event["willRetry"].as_bool().expect("willRetry is a bool"),
            error_message: event
                .get("errorMessage")
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        "auto_retry_start" => AgentSessionEvent::AutoRetryStart {
            attempt: count(event, "attempt"),
            max_attempts: count(event, "maxAttempts"),
            delay_ms: number(event, "delayMs"),
            error_message: text(event, "errorMessage").to_owned(),
        },
        "auto_retry_end" => AgentSessionEvent::AutoRetryEnd {
            success: event["success"].as_bool().expect("success is a bool"),
            attempt: count(event, "attempt"),
            final_error: event
                .get("finalError")
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        "summarization_retry_scheduled" => AgentSessionEvent::SummarizationRetryScheduled {
            attempt: count(event, "attempt"),
            max_attempts: count(event, "maxAttempts"),
            delay_ms: number(event, "delayMs"),
            error_message: text(event, "errorMessage").to_owned(),
        },
        "summarization_retry_attempt_start" => AgentSessionEvent::SummarizationRetryAttemptStart {
            source: match text(event, "source") {
                "branchSummary" => SummarizationSource::BranchSummary,
                "compaction" => {
                    SummarizationSource::Compaction(compaction_reason(text(event, "reason")))
                }
                other => panic!("unexpected summarization source {other}"),
            },
        },
        "summarization_retry_finished" => AgentSessionEvent::SummarizationRetryFinished,
        "bash_execution_update" => AgentSessionEvent::BashExecutionUpdate {
            id: event.get("id").and_then(Value::as_str).map(str::to_owned),
            delta: text(event, "delta").to_owned(),
        },
        _ => AgentSessionEvent::Agent {
            event: agent_event(event),
            parent_tool_call_id: event
                .get("parentToolCallId")
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
    }
}

#[test]
fn every_session_event_projects_to_the_original_wire_object() {
    let fixture = fixture();
    let mut projected = 0usize;
    let mut threw = 0usize;
    for case in cases(&fixture, "jsonEvents") {
        let name = text(case, "name");
        let event = session_event(case);
        let result = to_json_session_event(&event);
        match case.get("projected") {
            Some(_) => {
                let actual = result
                    .unwrap_or_else(|error| panic!("{name} must project: {error}"))
                    .to_json_text();
                // The one documented wire difference: the port's event has an id, not an entry.
                let expected = if name == "entry_appended" {
                    format!(
                        r#"{{"type":"entry_appended","entryId":"{}"}}"#,
                        text(&case["event"]["entry"], "id")
                    )
                } else {
                    text(case, "projected").to_owned()
                };
                assert_eq!(actual, expected, "the projection for {name}");
                projected += 1;
            }
            None => {
                let error = result.expect_err(&format!("{name} must refuse to project"));
                assert_eq!(
                    error.to_string(),
                    text(case, "threw"),
                    "the error text for {name}"
                );
                threw += 1;
            }
        }
    }
    assert_eq!(projected, 48, "the suite records 48 projecting events");
    assert_eq!(threw, 2, "the suite records both throwing inputs");
}

#[test]
fn session_events_keep_the_original_member_order() {
    let fixture = fixture();
    for case in cases(&fixture, "jsonEvents") {
        if case.get("projected").is_none() {
            continue;
        }
        if text(case, "name") == "entry_appended" {
            continue;
        }
        let expected: Value =
            serde_json::from_str(text(case, "projected")).expect("the projection is JSON");
        let actual: Value = serde_json::from_str(
            &to_json_session_event(&session_event(case))
                .expect("the case projects")
                .to_json_text(),
        )
        .expect("the projection is JSON");
        let actual_keys: Vec<&String> = actual.as_object().expect("an object").keys().collect();
        let expected_keys: Vec<&String> = expected.as_object().expect("an object").keys().collect();
        assert_eq!(
            actual_keys,
            expected_keys,
            "member order for {}",
            text(case, "name")
        );
    }
}

#[test]
fn a_nested_tool_event_adds_its_parent_after_the_agent_members() {
    let fixture = fixture();
    let case = cases(&fixture, "jsonEvents")
        .iter()
        .find(|case| text(case, "name") == "tool_execution_end_nested")
        .expect("the nested case is recorded");
    let AgentSessionEvent::Agent { event, .. } = session_event(case) else {
        panic!("a nested tool event is an agent event");
    };
    let mut projected = to_json_event(&event)
        .expect("the agent event projects")
        .to_json_text();
    projected.pop();
    let with_parent = format!("{projected},\"parentToolCallId\":\"call-1\"}}");
    assert_eq!(
        to_json_session_event(&session_event(case))
            .expect("the session event projects")
            .to_json_text(),
        with_parent
    );
}
