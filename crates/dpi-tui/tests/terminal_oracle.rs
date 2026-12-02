// Does the real terminal's input negotiation match the original?
//
// `ProcessTerminal` asks for the Kitty keyboard protocol and a DA1 sentinel, and the reply decides
// which key encoding every later keystroke arrives in — so a mis-parse silently changes how the
// whole application decodes keys. Both decisions are pure and are recorded here from
// `packages/tui/src/terminal.ts` by `tools/suites/terminal.mjs`.
//
// The reader thread, the reassembly buffer and the mode sequences are not pure and live in cargo
// tests in `src/terminal.rs` instead.

use dpi_tui::terminal::{
    KeyboardProtocolNegotiationSequence, is_keyboard_protocol_negotiation_sequence_prefix,
    parse_keyboard_protocol_negotiation_sequence, resolve_escape_timeout_ms,
};
use serde_json::Value;
use std::collections::HashMap;

fn fixture() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/terminal.json");
    let text = std::fs::read_to_string(path).expect("read terminal.json");
    serde_json::from_str(&text).expect("parse terminal.json")
}

/// The fixture's `parsed` field as the port's enum.
fn expected_negotiation(value: &Value) -> Option<KeyboardProtocolNegotiationSequence> {
    let parsed = value.get("parsed")?;
    if parsed.is_null() {
        return None;
    }
    match parsed["type"].as_str().expect("type") {
        "kitty-flags" => Some(KeyboardProtocolNegotiationSequence::KittyFlags(
            parsed["flags"].as_u64().expect("flags"),
        )),
        "device-attributes" => Some(KeyboardProtocolNegotiationSequence::DeviceAttributes),
        other => panic!("unhandled negotiation type {other:?}"),
    }
}

#[test]
fn negotiation_replies_match_oracle() {
    let data = fixture();
    let cases = data["negotiation"].as_array().expect("negotiation");
    let mut mismatches = Vec::new();

    for case in cases {
        let sequence = case["sequence"].as_str().expect("sequence");
        let expected = expected_negotiation(case);
        let actual = parse_keyboard_protocol_negotiation_sequence(sequence);
        if actual != expected {
            mismatches.push(format!(
                "{sequence:?}: expected {expected:?}, got {actual:?}"
            ));
        }

        // A parsed reply must not also look like a prefix waiting for more bytes: the read path
        // treats those two answers as "handle now" and "hold", so they must be disjoint.
        if actual.is_some() && is_keyboard_protocol_negotiation_sequence_prefix(sequence) {
            mismatches.push(format!(
                "{sequence:?}: parsed as a reply but also reported as an incomplete prefix"
            ));
        }
    }

    assert!(
        mismatches.is_empty(),
        "{} of {} negotiation cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

#[test]
fn escape_timeout_matches_oracle() {
    let data = fixture();
    let cases = data["escapeTimeout"].as_array().expect("escapeTimeout");
    let mut mismatches = Vec::new();

    for case in cases {
        // Build a lookup only from the keys this case sets, so one case cannot see another's
        // variables — which is exactly why the fixture records whole environments.
        let mut environment: HashMap<String, String> = HashMap::new();
        if let Some(entries) = case["environment"].as_object() {
            for (key, value) in entries {
                environment.insert(key.clone(), value.as_str().expect("string").to_string());
            }
        }
        let lookup = |name: &str| environment.get(name).cloned();

        let expected = case["timeoutMs"].as_f64().expect("timeoutMs");
        let actual = resolve_escape_timeout_ms(&lookup);
        // Both sides are f64 from the same arithmetic, so an exact compare is right here; the
        // fixture holds arithmetic results, not transcendental functions.
        if actual != expected {
            mismatches.push(format!(
                "{}: expected {expected}, got {actual}",
                case["environment"]
            ));
        }
    }

    assert!(
        mismatches.is_empty(),
        "{} of {} escape-timeout cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}
