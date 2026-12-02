// Does stdin sequence reassembly match the original, chunk boundary for chunk boundary?
//
// `StdinBuffer` decides where one keystroke ends and the next begins, from bytes whose chunk
// boundaries the terminal chooses. A disagreement here silently changes what the user typed, so
// every case in `fixtures/stdin_buffer.json` is a script of chunks recorded from the original by
// `tools/suites/stdin_buffer.mjs`, and each chunk's emitted sequences are compared in order.
//
// The Rust API is a return value rather than an event emitter, so the test folds events into the
// same `{kind, sequence|content}` shape the fixture records.

use dpi_tui::stdin_buffer::{StdinBuffer, StdinEvent};
use serde_json::Value;

fn fixture() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/stdin_buffer.json"
    );
    let text = std::fs::read_to_string(path).expect("read stdin_buffer.json");
    serde_json::from_str(&text).expect("parse stdin_buffer.json")
}

/// The fixture's emitted-event list as the bare pairs the port produces.
///
/// The original emits a paste as its own event kind; the port does the same, so the comparison is
/// (`"paste" | "data"`, payload).
fn expected(events: &Value) -> Vec<(String, String)> {
    events
        .as_array()
        .expect("emitted")
        .iter()
        .map(|event| {
            let kind = event["kind"].as_str().expect("kind").to_string();
            let payload = event["sequence"]
                .as_str()
                .or_else(|| event["content"].as_str())
                .expect("payload")
                .to_string();
            (kind, payload)
        })
        .collect()
}

fn actual(events: &[StdinEvent]) -> Vec<(String, String)> {
    events
        .iter()
        .map(|event| match event {
            StdinEvent::Data(sequence) => ("data".to_string(), sequence.clone()),
            StdinEvent::Paste(content) => ("paste".to_string(), content.clone()),
        })
        .collect()
}

#[test]
fn stdin_reassembly_matches_oracle() {
    let data = fixture();
    let cases = data["cases"].as_array().expect("cases");
    let mut mismatches = Vec::new();

    for case in cases {
        let name = case["name"].as_str().expect("name");

        // The original's options are `{timeout, escapeTimeout}`, both optional.
        let options = &case["options"];
        let mut buffer = if options.is_null() {
            StdinBuffer::new()
        } else {
            let sequence_timeout = options["timeout"]
                .as_u64()
                .unwrap_or(dpi_tui::stdin_buffer::DEFAULT_SEQUENCE_TIMEOUT_MS);
            let escape_timeout = options["escapeTimeout"]
                .as_u64()
                .unwrap_or(dpi_tui::stdin_buffer::DEFAULT_ESCAPE_TIMEOUT_MS);
            StdinBuffer::with_timeouts(sequence_timeout, escape_timeout)
        };

        for (index, step) in case["steps"].as_array().expect("steps").iter().enumerate() {
            let chunk = step["chunk"].as_str().expect("chunk");
            let expected_events = expected(&step["emitted"]);
            let actual_events = actual(&buffer.process(chunk));
            if expected_events != actual_events {
                mismatches.push(format!(
                    "{name} step {index} ({chunk:?}):\n  expected {expected_events:?}\n  actual   {actual_events:?}"
                ));
            }
        }

        // What is left buffered is what the original would release on its timeout.
        let expected_buffered = case["buffered"].as_str().expect("buffered");
        if buffer.buffer() != expected_buffered {
            mismatches.push(format!(
                "{name}: buffered expected {expected_buffered:?}, got {:?}",
                buffer.buffer()
            ));
        }

        // The configured windows, which `with_timeouts` carries. They are not the port's
        // `timeout_ms` deadline: that answers "how long until the pending buffer is released", and
        // is `None` when nothing is pending, so the two cannot be compared directly.
        let expected_escape = case["escapeTimeoutMs"].as_u64().expect("escapeTimeoutMs");
        if buffer.escape_timeout() != expected_escape {
            mismatches.push(format!(
                "{name}: escape timeout expected {expected_escape}, got {}",
                buffer.escape_timeout()
            ));
        }
        // The deadline the host would arm for whatever is actually pending.
        let pending = !expected_buffered.is_empty();
        let expected_deadline = pending.then(|| {
            if expected_buffered == "\x1b" {
                expected_escape
            } else {
                case["sequenceTimeoutMs"]
                    .as_u64()
                    .expect("sequenceTimeoutMs")
            }
        });
        if buffer.timeout_ms() != expected_deadline {
            mismatches.push(format!(
                "{name}: deadline expected {expected_deadline:?}, got {:?}",
                buffer.timeout_ms()
            ));
        }
    }

    assert!(
        mismatches.is_empty(),
        "{} of {} stdin-buffer cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}
