// The lazy setup-failure message, against the bytes the original produced.
//
// Recorded by running `createSetupErrorMessage` (extracted from `api/lazy.ts`) with
// `model = {id:"m-1", api:"openai-completions", provider:"openai"}`, `timestamp = 1234` and
// `stopReason = "error"`. The recorded text is the `RECORDED` constant below, byte for byte.
//
// The fields that matter: `content` empty, `usage` all-zero but fully present (not omitted), and
// `errorMessage` present, because a consumer matches on that text.

use dpi_ai::lazy::{ThrownValue, setup_error_message, setup_error_text, setup_stop_reason};
use dpi_ai_core::StopReason;
use dpi_ai_core::json::JsonValue;

/// `JSON.stringify` of the original's message for `new Error("load failed")`.
const RECORDED: &str = concat!(
    r#"{"role":"assistant","content":[],"api":"openai-completions","provider":"openai","#,
    r#""model":"m-1","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"#,
    r#""totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"#,
    r#""total":0}},"stopReason":"error","errorMessage":"load failed","timestamp":1234}"#
);

fn message() -> dpi_ai_core::message::AssistantMessage {
    setup_error_message(
        dpi_ai_core::ids::Api::from("openai-completions"),
        dpi_ai_core::ids::ProviderId::from("openai"),
        "m-1".to_string(),
        setup_stop_reason(false),
        setup_error_text(&ThrownValue::Message("load failed".to_string())),
        1234.0,
    )
}

#[test]
fn the_message_matches_the_recorded_bytes() {
    let text = serde_json::to_string(&message()).expect("serialises");
    assert_eq!(text, RECORDED);
}

#[test]
fn the_usage_block_is_present_and_zero_rather_than_omitted() {
    let text = serde_json::to_string(&message()).expect("serialises");
    // A consumer sums usage; an omitted block would be a missing number rather than a zero.
    assert!(text.contains(r#""totalTokens":0"#), "{text}");
    assert!(text.contains(r#""cost":{"input":0"#), "{text}");
}

#[test]
fn the_error_message_is_present_for_a_consumer_to_match() {
    let value =
        JsonValue::parse(&serde_json::to_string(&message()).expect("serialises")).expect("parses");
    assert_eq!(
        value.get("errorMessage").and_then(JsonValue::as_str),
        Some("load failed")
    );
    assert_eq!(
        value.get("stopReason").and_then(JsonValue::as_str),
        Some("error")
    );
    // `aborted` is the same shape with a different reason.
    let aborted = setup_error_message(
        dpi_ai_core::ids::Api::from("openai-completions"),
        dpi_ai_core::ids::ProviderId::from("openai"),
        "m-1".to_string(),
        setup_stop_reason(true),
        "cancel".to_string(),
        1234.0,
    );
    let value =
        JsonValue::parse(&serde_json::to_string(&aborted).expect("serialises")).expect("parses");
    assert_eq!(
        value.get("stopReason").and_then(JsonValue::as_str),
        Some("aborted")
    );
    assert_eq!(aborted.stop_reason, StopReason::Aborted);
}
