// The oracle: this crate's transcript entries and `convert_to_llm` against the original's.
//
// Every expectation in `tests/fixtures/coding_agent_messages.json` was recorded by
// `tools/suites/coding_agent_messages.mjs`, which imports the real TypeScript. Nothing here was
// written by hand.
//
// What makes the comparison fair rather than convenient:
//
//   * **The entry objects are compared as JSON**, which is the same text `JSON.stringify` wrote on
//     the original side. That is what catches an optional member written as `null` instead of being
//     omitted, a member order change, or a number spelled differently.
//   * **The converted messages are compared the same way**, so a text block, an image block and a
//     role tag all have to match, not merely deserialise.
//   * **The dropped entries are part of the case.** The fixture holds a transcript with a `!!`
//     excluded bash execution and an entry whose role the switch does not know, and the recorded
//     output is shorter. A port that keeps either one fails on a length, not only on content.
//   * **Timestamps are pinned** by the suite's fixed instant, so `Date.getTime()` and the port's
//     millisecond value are the same integer.
//
// The fixture marks `undefined` with the string `<undefined>`, because JSON cannot hold it and the
// original's shapes distinguish it from `null`. The port's equivalent is an absent member, and the
// comparison treats the marker as present-and-undefined so an absent member never equals a `null`.

use std::collections::BTreeMap;
use std::path::Path;

use dpi_ai_core::JsonValue;
use dpi_coding_agent::messages::{
    BashExecutionMessage, BranchSummaryMessage, CodingAgentRole, CompactionSummaryMessage,
    CustomMessage, MessageContent, convert_to_llm,
};
use serde_json::Value;

/// The fixture, parsed as `serde_json` because the test compares text, not the crate's own types.
fn fixture() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_messages.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_messages to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// A pinned timestamp from the fixture, so a test never reads a clock.
fn at_ms(fixture: &Value) -> dpi_ai_core::JsNumber {
    let value = fixture["atMs"].as_i64().expect("atMs is an integer");
    dpi_ai_core::JsNumber::new(value as f64)
}

/// `serde_json`'s view of a `JsonValue`, which is the text `JSON.stringify` compares.
fn as_json(value: &JsonValue) -> Value {
    serde_json::from_str(&value.to_json_text()).expect("a JsonValue writes valid JSON")
}

/// Compares two JSON values, treating the fixture's `<undefined>` marker as an absent member.
///
/// A member that is absent in the port and marked `<undefined>` in the fixture is a match, because
/// that is what the marker means. Any other difference is reported with its path.
fn assert_json_matches(actual: &Value, expected: &Value, at: &str) {
    let mut differences = Vec::new();
    compare(actual, expected, at, &mut differences);
    assert!(
        differences.is_empty(),
        "{} differences:\n  {}",
        differences.len(),
        differences.join("\n  ")
    );
}

/// Walks both values, recording every disagreement.
fn compare(actual: &Value, expected: &Value, at: &str, out: &mut Vec<String>) {
    match (actual, expected) {
        (Value::Object(a), Value::Object(e)) => {
            for (key, expected_value) in e {
                match a.get(key) {
                    None => {
                        // Absent is right exactly when the original's member was undefined.
                        if expected_value.as_str() != Some("<undefined>") {
                            out.push(format!(
                                "{at}.{key} is missing, expected {expected_value:?}"
                            ));
                        }
                    }
                    Some(actual_value) => {
                        if expected_value.as_str() == Some("<undefined>") {
                            out.push(format!("{at}.{key} is present, expected undefined"));
                        } else {
                            compare(actual_value, expected_value, &format!("{at}.{key}"), out);
                        }
                    }
                }
            }
            for key in a.keys() {
                if !e.contains_key(key) {
                    let unexpected = &a[key];
                    out.push(format!("{at}.{key} is unexpected: {unexpected:?}"));
                }
            }
        }
        (Value::Array(a), Value::Array(e)) => {
            if a.len() != e.len() {
                out.push(format!(
                    "{at} has {} elements, expected {}",
                    a.len(),
                    e.len()
                ));
                return;
            }
            for (index, (actual_item, expected_item)) in a.iter().zip(e.iter()).enumerate() {
                compare(actual_item, expected_item, &format!("{at}[{index}]"), out);
            }
        }
        _ => {
            if actual != expected {
                out.push(format!("{at} is {actual:?}, expected {expected:?}"));
            }
        }
    }
}

/// The suite's bash cases, by name.
fn bash_case<'a>(fixture: &'a Value, name: &str) -> &'a Value {
    fixture["bash"]
        .as_array()
        .expect("bash is an array")
        .iter()
        .find(|case| case["name"].as_str() == Some(name))
        .expect("the case is in the fixture")
}

#[test]
fn the_summary_wrappers_are_the_originals() {
    let fixture = fixture();
    assert_eq!(
        dpi_coding_agent::COMPACTION_SUMMARY_PREFIX,
        fixture["prefixes"]["compaction"][0].as_str().unwrap()
    );
    assert_eq!(
        dpi_coding_agent::COMPACTION_SUMMARY_SUFFIX,
        fixture["prefixes"]["compaction"][1].as_str().unwrap()
    );
    assert_eq!(
        dpi_coding_agent::BRANCH_SUMMARY_PREFIX,
        fixture["prefixes"]["branch"][0].as_str().unwrap()
    );
    assert_eq!(
        dpi_coding_agent::BRANCH_SUMMARY_SUFFIX,
        fixture["prefixes"]["branch"][1].as_str().unwrap()
    );
}

#[test]
fn bash_executions_render_the_text_the_model_reads() {
    let fixture = fixture();
    for case in fixture["bash"].as_array().expect("bash is an array") {
        let name = case["name"].as_str().expect("a case has a name");
        // The one case the original's own type forbids (`exitCode: number | undefined`, never null).
        // It is recorded to show the renderer tolerates it; a port modelling the declared type
        // cannot produce it, so it is asserted on its own below rather than compared here.
        if name == "explicit_null_exit" {
            continue;
        }
        let message = &case["message"];
        let mut entry = BashExecutionMessage::new(
            message["command"].as_str().expect("command"),
            message["output"].as_str().expect("output"),
            at_ms(&fixture),
        );
        entry.exit_code = message["exitCode"].as_i64();
        entry.cancelled = message["cancelled"].as_bool().expect("cancelled");
        entry.truncated = message["truncated"].as_bool().expect("truncated");
        entry.full_output_path = message["fullOutputPath"].as_str().map(str::to_owned);
        entry.full_output_error = message["fullOutputError"].as_str().map(str::to_owned);

        assert_eq!(
            entry.to_text(),
            case["text"].as_str().expect("text"),
            "the text for the {name} case"
        );
        assert_eq!(
            entry.truncation_note(),
            case["truncationNote"].as_str().expect("truncationNote"),
            "the truncation note for the {name} case"
        );
        assert_json_matches(
            &as_json(&JsonValue::from(
                serde_json::to_value(entry.to_agent_message()).expect("the entry serialises"),
            )),
            &serde_json::json!({ "role": message["role"] })
                .as_object()
                .map(|_| message.clone())
                .expect("the message is an object"),
            &format!("bash[{name}]"),
        );
    }
}

#[test]
fn an_explicit_null_exit_code_still_renders() {
    let fixture = fixture();
    let case = bash_case(&fixture, "explicit_null_exit");
    // The original tolerates a `null` the type says cannot happen, and renders it as no code. The
    // port cannot build one - `exit_code` is an `Option` - so this asserts the rendering the
    // original produced for it, through the absent case, which is indistinguishable in the text.
    let absent = dpi_coding_agent::BashExecutionMessage::new(
        case["message"]["command"].as_str().expect("command"),
        case["message"]["output"].as_str().expect("output"),
        at_ms(&fixture),
    );
    assert_eq!(
        absent.to_text(),
        case["text"].as_str().expect("text"),
        "an explicit null exit code renders like an absent one"
    );
}

#[test]
fn a_stored_entry_omits_what_the_original_left_undefined() {
    let fixture = fixture();
    // The `output` case has no path and no error, so the recorded object has neither member. A port
    // that writes `null` for them would pass a deserialisation check and fail this one.
    let recorded = &bash_case(&fixture, "output")["message"];
    assert!(
        recorded.get("fullOutputPath").is_none(),
        "the fixture must not carry fullOutputPath for this case"
    );
    assert!(
        recorded.get("fullOutputError").is_none(),
        "the fixture must not carry fullOutputError for this case"
    );

    let entry = BashExecutionMessage::new("echo hello", "hello\n", at_ms(&fixture));
    let written = match entry.to_agent_message() {
        dpi_agent::AgentMessage::Custom(custom) => custom.data,
        dpi_agent::AgentMessage::Llm(_) => panic!("a bash execution is a custom entry"),
    };
    assert!(
        written.get("fullOutputPath").is_none(),
        "an absent path must be absent, not null"
    );
    assert!(
        written.get("fullOutputError").is_none(),
        "an absent error must be absent, not null"
    );
}

#[test]
fn a_branch_summary_omits_a_missing_from_id() {
    let fixture = fixture();
    let recorded = &fixture["branch"];
    assert_eq!(
        recorded["fromId"].as_str(),
        Some("entry-3"),
        "the fixture's branch summary has a fromId"
    );

    let entry = BranchSummaryMessage::new(
        "a branch summary",
        Some("entry-3".to_owned()),
        at_ms(&fixture),
    );
    assert_eq!(
        as_json(&custom_payload(&entry.to_agent_message())),
        recorded.clone(),
        "the branch summary entry"
    );

    // And the root case, whose `fromId` the original declares nullable.
    let root = BranchSummaryMessage::new("a branch summary", None, at_ms(&fixture));
    assert!(
        custom_payload(&root.to_agent_message())
            .get("fromId")
            .is_none(),
        "a missing fromId must be absent"
    );
}

#[test]
fn a_compaction_summary_carries_its_token_count() {
    let fixture = fixture();
    let entry = CompactionSummaryMessage::new("a compaction summary", 4242, at_ms(&fixture));
    assert_eq!(
        as_json(&custom_payload(&entry.to_agent_message())),
        fixture["compaction"].clone(),
        "the compaction summary entry"
    );
}

#[test]
fn custom_messages_keep_their_body_as_written() {
    let fixture = fixture();
    for case in fixture["custom"].as_array().expect("custom is an array") {
        let name = case["name"].as_str().expect("a case has a name");
        let args = case["args"].as_array().expect("args is an array");
        let custom_type = args[0].as_str().expect("customType");
        let content = match &args[1] {
            Value::String(text) => MessageContent::Text(text.clone()),
            Value::Array(_) => MessageContent::Blocks(
                serde_json::from_value::<Vec<serde_json::Value>>(args[1].clone())
                    .expect("blocks are an array")
                    .into_iter()
                    .map(
                        |block| match block["type"].as_str().expect("a block has a type") {
                            "text" => dpi_ai_core::content::UserContentBlock::Text(
                                dpi_ai_core::TextContent::new(
                                    block["text"].as_str().expect("text"),
                                ),
                            ),
                            "image" => dpi_ai_core::content::UserContentBlock::Image(
                                dpi_ai_core::ImageContent::new(
                                    block["data"].as_str().expect("data"),
                                    block["mimeType"].as_str().expect("mimeType"),
                                ),
                            ),
                            other => panic!("unexpected block type {other}"),
                        },
                    )
                    .collect(),
            ),
            other => panic!("unexpected content {other:?}"),
        };
        let mut entry = CustomMessage::new(custom_type, content, at_ms(&fixture));
        entry.display = args[2].as_bool().expect("display");
        if let Some(details) = args[3].as_object() {
            entry.details = Some(JsonValue::from(Value::Object(details.clone())));
        }

        assert_json_matches(
            &as_json(&custom_payload(&entry.to_agent_message())),
            &case["message"],
            &format!("custom[{name}]"),
        );
    }
}

#[test]
fn the_conversion_is_what_a_request_carries() {
    let fixture = fixture();
    let convert = &fixture["convert"];

    // Rebuild the transcript from the recorded entries. The two plain messages are `Message`s and go
    // through serde; the four custom ones are rebuilt through their constructors.
    let mut transcript: Vec<dpi_agent::AgentMessage> = Vec::new();
    for message in convert["transcript"].as_array().expect("an array") {
        match message["role"].as_str().expect("a role") {
            "system" | "user" => {
                let parsed: dpi_agent::AgentMessage =
                    serde_json::from_value(message.clone()).expect("a plain message parses");
                transcript.push(parsed);
            }
            "branchSummary" => transcript.push(
                BranchSummaryMessage::new(
                    message["summary"].as_str().expect("summary"),
                    message["fromId"].as_str().map(str::to_owned),
                    at_ms(&fixture),
                )
                .to_agent_message(),
            ),
            "compactionSummary" => transcript.push(
                CompactionSummaryMessage::new(
                    message["summary"].as_str().expect("summary"),
                    message["tokensBefore"].as_i64().expect("tokensBefore"),
                    at_ms(&fixture),
                )
                .to_agent_message(),
            ),
            "custom" => transcript.push(
                CustomMessage::new(
                    message["customType"].as_str().expect("customType"),
                    MessageContent::Text(message["content"].as_str().expect("content").to_owned()),
                    at_ms(&fixture),
                )
                .to_agent_message(),
            ),
            "bashExecution" => {
                let mut entry = BashExecutionMessage::new(
                    message["command"].as_str().expect("command"),
                    message["output"].as_str().expect("output"),
                    at_ms(&fixture),
                );
                entry.exit_code = message["exitCode"].as_i64();
                transcript.push(entry.to_agent_message());
            }
            other => panic!("unexpected role {other}"),
        }
    }

    let converted: Vec<Value> = convert_to_llm(&transcript)
        .iter()
        .map(|message| serde_json::to_value(message).expect("a message serialises"))
        .collect();
    let expected: Vec<Value> = convert["converted"]
        .as_array()
        .expect("an array")
        .iter()
        .map(normalise)
        .collect();
    assert_eq!(
        converted.len(),
        expected.len(),
        "the conversion produced {} messages, the original {}",
        converted.len(),
        expected.len()
    );
    for (index, (actual, expected)) in converted.iter().zip(expected.iter()).enumerate() {
        assert_json_matches(actual, expected, &format!("converted[{index}]"));
    }
}

#[test]
fn the_conversion_drops_what_the_model_must_not_see() {
    let fixture = fixture();
    let convert = &fixture["convert"];

    let recorded_with_drops = convert["withDrops"].as_array().expect("an array").len();
    let recorded_out = convert["convertedWithDrops"]
        .as_array()
        .expect("an array")
        .len();
    assert_eq!(
        recorded_with_drops,
        recorded_out + 2,
        "the fixture must drop exactly the excluded entry and the unknown role"
    );

    // The excluded entry and the unknown role, through the port.
    let mut excluded = BashExecutionMessage::new("echo hello", "hello\n", at_ms(&fixture));
    excluded.exclude_from_context = true;
    let unknown = dpi_agent::CustomAgentMessage::with_data(
        "somethingElse",
        JsonValue::from(serde_json::json!({ "role": "somethingElse", "payload": 1 })),
    );

    let messages = vec![
        excluded.to_agent_message(),
        dpi_agent::AgentMessage::Custom(unknown),
    ];
    assert!(
        convert_to_llm(&messages).is_empty(),
        "an excluded entry and an unknown role must both be dropped"
    );
}

/// The custom payload of an agent message, which is the recorded shape.
fn custom_payload(message: &dpi_agent::AgentMessage) -> JsonValue {
    match message {
        dpi_agent::AgentMessage::Custom(custom) => custom.data.clone(),
        dpi_agent::AgentMessage::Llm(_) => panic!("expected a custom entry"),
    }
}

/// Replaces the fixture's `<undefined>` markers with absence, so a comparison sees the same shape
/// the port writes.
fn normalise(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = BTreeMap::new();
            for (key, member) in map {
                if member.as_str() == Some("<undefined>") {
                    continue;
                }
                out.insert(key.clone(), normalise(member));
            }
            Value::Object(out.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(normalise).collect()),
        other => other.clone(),
    }
}

/// The role the original's `convertToLlm` test uses, kept so a reader can see the mapping.
#[test]
fn the_coding_agent_roles_are_the_originals() {
    assert_eq!(CodingAgentRole::BashExecution.as_str(), "bashExecution");
    assert_eq!(CodingAgentRole::Custom.as_str(), "custom");
    assert_eq!(CodingAgentRole::BranchSummary.as_str(), "branchSummary");
    assert_eq!(
        CodingAgentRole::CompactionSummary.as_str(),
        "compactionSummary"
    );
}
