// Round-trip oracle for the message model and streaming contract.
//
// `tools/suites/ai_types.mjs` records each value's `JSON.stringify` output, built from the TypeScript
// type declarations in `packages/ai/src/types.ts` and the per-provider option modules, and records
// the original `AssistantMessageEventStream`'s own behaviour for a set of event sequences. This test
// deserialises every recorded value into the Rust type named beside it and re-serialises it,
// requiring the exact original bytes.
//
// Byte equality is the right assertion here, not semantic equality: the crate exists so a consumer
// can serialise these values into provider requests and session files, and a difference in a key's
// name, a key's order, a member appearing that was absent, `null` becoming absent, `3.0` instead of
// `3`, or `1e-6` instead of `0.000001` is a wire bug. A round trip that "parses back to an equal
// value" would hide all of those.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use dpi_ai_core::content::{TextContent, ToolCall};
use dpi_ai_core::options::ProviderRequestOptions;
use dpi_ai_core::*;

fn fixture() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/ai_types.json");
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

/// Deserialises `json` into `T`, re-serialises it, and asserts the bytes are unchanged.
fn assert_round_trip<T>(name: &str, json: &str)
where
    T: DeserializeOwned + Serialize,
{
    let value: T = serde_json::from_str(json).unwrap_or_else(|error| {
        panic!(
            "case {name}: cannot deserialise into {}: {error}\n  {json}",
            std::any::type_name::<T>()
        )
    });
    let again = serde_json::to_string(&value)
        .unwrap_or_else(|error| panic!("case {name}: cannot serialise: {error}"));
    assert_eq!(again, json, "case {name}: round trip changed the JSON");
}

/// Dispatches one fixture case to the Rust type its `type` field names.
///
/// The match is exhaustive over the names the suite records; an unknown name fails the test rather
/// than being skipped, so a case added to the suite without a Rust type is a failure and not a
/// silently unverified line in the fixture.
fn assert_case(case: &Value) {
    let name = case["name"].as_str().expect("case name");
    let type_name = case["type"].as_str().expect("case type");
    let json = case["json"].as_str().expect("case json");
    match type_name {
        "TextContent" => assert_round_trip::<TextContent>(name, json),
        "TextSignatureV1" => assert_round_trip::<TextSignature>(name, json),
        "ThinkingContent" => assert_round_trip::<content::ThinkingContent>(name, json),
        "ImageContent" => assert_round_trip::<ImageContent>(name, json),
        "ToolCall" => assert_round_trip::<ToolCall>(name, json),
        "SystemMessage" => assert_round_trip::<SystemMessage>(name, json),
        "UserMessage" => assert_round_trip::<UserMessage>(name, json),
        "AssistantMessage" => assert_round_trip::<AssistantMessage>(name, json),
        "ToolResultMessage" => assert_round_trip::<ToolResultMessage>(name, json),
        "Message" => assert_round_trip::<Message>(name, json),
        "JsonValue" => assert_round_trip::<JsonValue>(name, json),
        "JsonObject" => assert_round_trip::<JsonObject>(name, json),
        "Usage" => assert_round_trip::<Usage>(name, json),
        "ClientIdentity" => assert_round_trip::<ClientIdentity>(name, json),
        "ProviderRequestOptions" => assert_round_trip::<ProviderRequestOptions>(name, json),
        "StreamOptions" => assert_round_trip::<StreamOptions>(name, json),
        "SimpleStreamOptions" => assert_round_trip::<SimpleStreamOptions>(name, json),
        "DeferredFetchOptions" => assert_round_trip::<DeferredFetchOptions>(name, json),
        "AnthropicOptions" => assert_round_trip::<AnthropicOptions>(name, json),
        "BedrockOptions" => assert_round_trip::<BedrockOptions>(name, json),
        "GoogleOptions" => assert_round_trip::<GoogleOptions>(name, json),
        "GoogleVertexOptions" => assert_round_trip::<GoogleVertexOptions>(name, json),
        "MistralOptions" => assert_round_trip::<MistralOptions>(name, json),
        "OpenAIResponsesOptions" => assert_round_trip::<OpenAIResponsesOptions>(name, json),
        "AzureEndpointOptions" => assert_round_trip::<AzureEndpointOptions>(name, json),
        "AzureOpenAIResponsesOptions" => {
            assert_round_trip::<AzureOpenAIResponsesOptions>(name, json)
        }
        "OpenAICodexResponsesOptions" => {
            assert_round_trip::<OpenAICodexResponsesOptions>(name, json)
        }
        "OpenAICompletionsOptions" => assert_round_trip::<OpenAICompletionsOptions>(name, json),
        "DpiMessagesOptions" => assert_round_trip::<DpiMessagesOptions>(name, json),
        "Model" => assert_round_trip::<AnyModel>(name, json),
        "ImageModel" => assert_round_trip::<AnyModel>(name, json),
        "ClassifierModel" => assert_round_trip::<AnyModel>(name, json),
        "Context" => assert_round_trip::<Context>(name, json),
        "TranscriptContext" => assert_round_trip::<TranscriptContext>(name, json),
        "AssistantImages" => assert_round_trip::<AssistantImages>(name, json),
        "AssistantMessageEvent" => assert_round_trip::<AssistantMessageEvent>(name, json),
        other => panic!("case {name}: fixture names type {other}, which this test does not cover"),
    }
}

#[test]
fn every_case_round_trips_byte_for_byte() {
    let data = fixture();
    let cases = data["cases"].as_array().expect("cases array");
    assert!(
        cases.len() >= 90,
        "the fixture should carry every message, event and option shape, found {}",
        cases.len()
    );

    let mut failures = Vec::new();
    for case in cases {
        let name = case["name"].as_str().unwrap_or("<unnamed>").to_string();
        let outcome = std::panic::catch_unwind(|| assert_case(case));
        if outcome.is_err() {
            failures.push(name);
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases failed: {failures:?}",
        failures.len(),
        cases.len()
    );
}

#[test]
fn every_fixture_case_name_is_unique() {
    let data = fixture();
    let cases = data["cases"].as_array().expect("cases array");
    let mut seen = std::collections::BTreeSet::new();
    for case in cases {
        let name = case["name"].as_str().expect("case name");
        assert!(seen.insert(name.to_string()), "duplicate case name {name}");
    }
}

#[test]
fn every_event_variant_is_covered() {
    let data = fixture();
    let cases = data["cases"].as_array().expect("cases array");
    let mut variants = std::collections::BTreeSet::new();
    for case in cases {
        if case["type"] != "AssistantMessageEvent" {
            continue;
        }
        let value: AssistantMessageEvent =
            serde_json::from_str(case["json"].as_str().expect("json")).expect("event");
        variants.insert(value.type_name());
    }
    // All twelve variants of the protocol.
    for expected in [
        "start",
        "text_start",
        "text_delta",
        "text_end",
        "thinking_start",
        "thinking_delta",
        "thinking_end",
        "toolcall_start",
        "toolcall_delta",
        "toolcall_end",
        "done",
        "error",
    ] {
        assert!(
            variants.contains(expected),
            "no fixture case for the {expected} event"
        );
    }
    assert_eq!(
        variants.len(),
        12,
        "unexpected extra event variants: {variants:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// The stream contract, asserted against sequences recorded from the original implementation.
// ---------------------------------------------------------------------------------------------

/// One recorded scenario: the events pushed, the events a consumer observed, and the result.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedStream {
    /// The exact events pushed into the original stream, as JSON.
    pushed_json: Vec<String>,
    /// The event types the original's async iterator yielded.
    observed: Vec<String>,
    /// `"number"` or `"absent"`: whether the terminal message carried `durationMs`.
    duration_ms: String,
}

fn recorded(data: &Value, name: &str) -> RecordedStream {
    serde_json::from_value(data["streams"][name].clone())
        .unwrap_or_else(|error| panic!("stream scenario {name}: {error}"))
}

/// Replays a scenario's pushed events through the port's stream and returns what a consumer sees.
fn replay(scenario: &RecordedStream) -> (Vec<String>, Option<AssistantMessage>) {
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::host());
    for json in &scenario.pushed_json {
        let event: AssistantMessageEvent = serde_json::from_str(json).expect("pushed event");
        sender.push(event);
    }
    sender.end(None);
    let mut observed = Vec::new();
    while let Some(event) = stream.next() {
        observed.push(event.type_name().to_string());
    }
    (observed, stream.result())
}

#[test]
fn stream_event_order_matches_the_original() {
    let data = fixture();
    for name in [
        "success",
        "error_only",
        "start_then_error",
        "aborted",
        "after_terminal_dropped",
        "end_without_result",
        "forwarded_untimed",
        "fresh_timed",
        "already_timed",
    ] {
        let scenario = recorded(&data, name);
        let (observed, _) = replay(&scenario);
        assert_eq!(
            observed, scenario.observed,
            "scenario {name}: the port's event order differs from the original's"
        );
    }
}

#[test]
fn stream_events_after_the_terminal_one_are_dropped() {
    let data = fixture();
    let scenario = recorded(&data, "after_terminal_dropped");
    // Sanity: the original did drop them, so the assertion below is about dropping, not ordering.
    assert_eq!(scenario.pushed_json.len(), 4);
    assert_eq!(scenario.observed, vec!["start", "done"]);

    let (observed, result) = replay(&scenario);
    assert_eq!(observed, scenario.observed);
    assert!(result.is_some(), "the `done` event supplies the result");
}

#[test]
fn the_terminal_success_case_carries_the_final_message() {
    let data = fixture();
    let scenario = recorded(&data, "success");
    let (observed, result) = replay(&scenario);
    assert_eq!(observed, scenario.observed);

    let result = result.expect("a terminal result");
    assert_eq!(result.stop_reason, StopReason::Stop);
    assert_eq!(result.text(), "Here is the file.");
}

#[test]
fn the_terminal_error_case_carries_the_error_message() {
    let data = fixture();
    let scenario = recorded(&data, "start_then_error");
    let (observed, result) = replay(&scenario);
    assert_eq!(observed, scenario.observed);

    let result = result.expect("a terminal result");
    assert_eq!(result.stop_reason, StopReason::Error);
    assert_eq!(result.error_message.as_deref(), Some("Overloaded"));
}

#[test]
fn cancellation_is_an_aborted_error_event() {
    let data = fixture();
    let scenario = recorded(&data, "aborted");

    // Cancelling the shared token is what a producer polls; the terminal event is still an `error`
    // event with `reason: "aborted"`, exactly as in the original.
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::host());
    let cancel = stream.cancel_token();
    cancel.cancel();
    assert!(stream.is_cancelled());

    for json in &scenario.pushed_json {
        let event: AssistantMessageEvent = serde_json::from_str(json).expect("pushed event");
        sender.push(event);
    }
    sender.end(None);

    let mut observed = Vec::new();
    while let Some(event) = stream.next() {
        observed.push(event.type_name().to_string());
    }
    assert_eq!(observed, scenario.observed);

    let result = stream.result().expect("a terminal result");
    assert_eq!(result.stop_reason, StopReason::Aborted);
    assert_eq!(
        ErrorReason::from_stop_reason(result.stop_reason),
        Some(ErrorReason::Aborted)
    );
}

#[test]
fn duration_stamping_follows_the_original() {
    let data = fixture();
    for name in ["forwarded_untimed", "fresh_timed", "already_timed"] {
        let scenario = recorded(&data, name);
        let (_, result) = replay(&scenario);
        let result = result.expect("a terminal result");
        let has_duration = result.duration_ms.is_some();
        match scenario.duration_ms.as_str() {
            "number" => assert!(has_duration, "scenario {name}: expected a duration"),
            "absent" => assert!(!has_duration, "scenario {name}: expected no duration"),
            other => panic!("unexpected duration marker {other}"),
        }
        if name == "already_timed" {
            // A forwarded message keeps its own value instead of being re-timed.
            assert_eq!(result.duration_ms, Some(JsNumber::new(4242.0)));
        }
    }
}
