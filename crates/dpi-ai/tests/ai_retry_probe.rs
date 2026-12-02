// The retry classifier against texts chosen to separate a phrase list from a regex.
//
// `tests/fixtures/ai_retry.json` records 143 classification cases and is the oracle. This suite is the
// narrower question that oracle cannot answer: whether the classifier's *patterns* are faithful, not
// only whether the recorded texts happen to be classified right.
//
// The reason to care is concrete. An earlier implementation of `is_retryable_assistant_error` was a
// substring phrase list; it agreed with the recorded corpus and disagreed with the original on 39 of
// 117 texts a reader would write, because the original's patterns are regexes with lookarounds (a bare
// `503` matches, `error 5030` does not) and optional characters (`rate.?limit`). Two implementations
// that differ only on text nobody recorded are indistinguishable to an oracle.
//
// Every expectation here is recorded by `tools/suites/ai_retry_probe.mjs`, which runs the real
// TypeScript. Nothing is hand-written.

use std::path::Path;

use dpi_ai::agent_loop_helpers::is_retryable_assistant_error;
use dpi_ai_core::{Api, AssistantMessage, JsNumber, ProviderId, StopReason};
use serde_json::Value;

/// The fixture `tools/suites/ai_retry_probe.mjs` wrote.
fn probes() -> Vec<(String, String, bool)> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ai_retry_probe.json");
    let text = std::fs::read_to_string(&path)
        .expect("run `node tools/suites/ai_retry_probe.mjs > tests/fixtures/ai_retry_probe.json`");
    let parsed: Value = serde_json::from_str(&text).expect("the probe fixture is JSON");
    parsed
        .as_array()
        .expect("the probe fixture is an array")
        .iter()
        .map(|probe| {
            (
                probe["text"].as_str().expect("a probe text").to_owned(),
                probe["why"].as_str().expect("a probe rationale").to_owned(),
                probe["retryable"].as_bool().expect("a recorded verdict"),
            )
        })
        .collect()
}

/// An error message the classifier reads, with `errorMessage` set and `stopReason` error.
fn failed(error_message: &str) -> AssistantMessage {
    let mut message = AssistantMessage::pending(
        Api::from("anthropic-messages"),
        ProviderId::from("anthropic"),
        "claude-opus-4-7",
        JsNumber::new(1_700_000_000_000.0),
    );
    message.stop_reason = StopReason::Error;
    message.error_message = Some(error_message.to_owned());
    message
}

#[test]
fn every_probe_is_classified_the_way_the_original_classifies_it() {
    let probes = probes();
    assert!(
        probes.len() >= 40,
        "expected the whole probe set, found {}",
        probes.len()
    );

    let mut disagreements = Vec::new();
    for (text, why, expected) in &probes {
        let actual = is_retryable_assistant_error(&failed(text));
        if actual != *expected {
            disagreements.push(format!(
                "{text:?} ({why}): the original says {expected}, this port says {actual}"
            ));
        }
    }
    assert!(
        disagreements.is_empty(),
        "the classifier disagrees with the original on {} of {} probes:\n  {}",
        disagreements.len(),
        probes.len(),
        disagreements.join("\n  ")
    );
}

#[test]
fn a_non_error_message_is_never_retryable() {
    // The original's first guard: a message that did not fail is never retried, however alarming its
    // text. This is what stops a successful reply containing the word "overloaded" from re-running.
    let mut message = failed("overloaded");
    message.stop_reason = StopReason::Stop;
    message.error_message = Some("overloaded".to_owned());
    assert!(!is_retryable_assistant_error(&message));

    // And an error with no message is not retried either, because nothing classifies it.
    let mut message = failed("overloaded");
    message.error_message = None;
    assert!(!is_retryable_assistant_error(&message));
}
