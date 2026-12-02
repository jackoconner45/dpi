// The oracle: the nested-call record and the session export against the original's.
//
// Every expectation in `tests/fixtures/coding_agent_nested_calls.json` was recorded by
// `tools/suites/coding_agent_nested_calls.mjs`, which drives the real
// `packages/coding-agent/src/core/{nested-tool-calls,session-export}.ts`. Nothing is hand-written.
//
// The two things this suite exists to catch:
//
//   * **A silent truncation.** The record travels in the transcript, so arguments past a size limit are
//     replaced by their byte count and calls past the count are dropped - and `complete` becomes
//     false. A port that truncated quietly would hand a reader a record that looks whole.
//   * **A copied `parentId`.** An export's header is new, so its first entry is the root. Copying the
//     live session's links would reference entries the exported file does not hold.

use std::path::Path;

use dpi_ai_core::{Extra, JsNumber, JsonObject, Usage, UsageCost};
use dpi_coding_agent::core::nested_tool_calls::NestedCallRecorder;
use dpi_coding_agent::core::session_export::serialize_session_branch;
use dpi_coding_agent::session_manager::{NewSessionOptions, SessionClock, SessionManager};
use dpi_coding_agent::utils::paths::PathPlatform;
use serde_json::Value;

/// The instant the header and the model-change entry carry.
///
/// It is deliberately not `AT_MS`, because the original's `appendModelChange` calls the wall clock
/// itself rather than taking a timestamp: in the recorded export the header and the model change share
/// one stamp string, and the messages carry another. A harness that pinned all three to one instant
/// would agree with itself and disagree with the original about how many distinct stamps the file has.
const HEADER_MS: f64 = 1_767_323_100_000.0;

/// The fixture.
fn fixture() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_nested_calls.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_nested_calls to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// One recorded case by name.
fn case(fixture: &Value, name: &str) -> Value {
    fixture["cases"]
        .as_array()
        .expect("cases is an array")
        .iter()
        .find(|case| case["name"] == name)
        .unwrap_or_else(|| panic!("the fixture records {name}"))
        .clone()
}

/// The recorded record, as the crate's own text.
fn assert_snapshot(actual: Option<dpi_ai_core::NestedToolCalls>, expected: &Value, at: &str) {
    if expected.is_null() {
        assert!(
            actual.is_none(),
            "{at}: no nested call was made, so the summary must be absent, not an empty record"
        );
        return;
    }
    let actual = actual.unwrap_or_else(|| panic!("{at}: expected a record, got none"));
    let text = serde_json::to_string(&actual).expect("the record serialises");
    let actual: Value = serde_json::from_str(&text).expect("the record is JSON");

    assert_eq!(
        actual["complete"], expected["complete"],
        "{at}: completeness differs"
    );
    let actual_calls = actual["calls"].as_array().expect("calls is an array");
    let expected_calls = expected["calls"].as_array().expect("calls is an array");
    assert_eq!(
        actual_calls.len(),
        expected_calls.len(),
        "{at}: the recorded call count differs"
    );
    for (index, (actual, expected)) in actual_calls.iter().zip(expected_calls.iter()).enumerate() {
        // The recorded members, compared field by field: a member the original omits must be absent
        // here too, which is what makes the truncation visible.
        for key in ["id", "name", "status"] {
            assert_eq!(
                actual.get(key),
                expected.get(key),
                "{at}[{index}].{key} differs"
            );
        }
        assert_eq!(
            actual.get("arguments").map(Value::is_null),
            expected.get("arguments").map(Value::is_null),
            "{at}[{index}]: whether the arguments were kept differs"
        );
        if let Some(bytes) = expected.get("argumentsBytes") {
            assert_eq!(
                actual.get("argumentsBytes"),
                Some(bytes),
                "{at}[{index}]: the dropped arguments' size differs"
            );
        }
        if let Some(error) = expected.get("error").and_then(Value::as_str) {
            let actual_error = actual
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or_default();
            assert_eq!(
                actual_error.chars().count(),
                error.chars().count(),
                "{at}[{index}]: the error text is cut to a different length"
            );
        }
    }
}

// -------------------------------------------------------------------------------------------------
// The record's limits.
// -------------------------------------------------------------------------------------------------

#[test]
fn no_nested_call_records_nothing_rather_than_an_empty_record() {
    let fixture = fixture();
    let recorder = NestedCallRecorder::new();
    // A recorder nobody used answers `None`, not `{ calls: [], complete: true }`: the distinction is
    // what tells a reader whether a codemode script ran at all.
    assert!(
        recorder.snapshot().is_none(),
        "an unused recorder records nothing"
    );
    assert_snapshot(
        recorder.snapshot(),
        &case(&fixture, "none")["snapshot"],
        "none",
    );
}

#[test]
fn a_finished_call_is_recorded_with_its_status() {
    let fixture = fixture();
    let recorder = NestedCallRecorder::new();
    let record = recorder.start("c1/1", "read", &json_object(r#"{"path":"a.txt"}"#), 0.0);
    recorder.finish(record, false, "", 0.0);
    assert_snapshot(
        recorder.snapshot(),
        &case(&fixture, "one-ok")["snapshot"],
        "one-ok",
    );

    // And a failed call carries its error text.
    let recorder = NestedCallRecorder::new();
    let record = recorder.start("c1/1", "bash", &json_object(r#"{"command":"false"}"#), 0.0);
    recorder.finish(record, true, "exit code 1: not found", 0.0);
    assert_snapshot(
        recorder.snapshot(),
        &case(&fixture, "one-error")["snapshot"],
        "one-error",
    );
}

#[test]
fn an_over_long_error_is_cut_to_the_recorded_length() {
    let fixture = fixture();
    let recorded = case(&fixture, "error-truncated");
    let limit = fixture["limits"]["maxErrorChars"]
        .as_u64()
        .expect("the error limit") as usize;

    let recorder = NestedCallRecorder::new();
    let record = recorder.start("c1/1", "bash", &json_object(r#"{"command":"x"}"#), 0.0);
    recorder.finish(record, true, &"e".repeat(limit + 50), 0.0);
    assert_snapshot(
        recorder.snapshot(),
        &recorded["snapshot"],
        "error-truncated",
    );

    // The cut is to the limit, not to some other length.
    let snapshot = recorder.snapshot().expect("a record");
    assert_eq!(
        snapshot.calls[0].error.as_deref().map(str::len),
        Some(limit),
        "the error text is cut to the recorded limit"
    );
}

#[test]
fn a_call_that_never_finished_makes_the_record_incomplete() {
    let fixture = fixture();
    let recorder = NestedCallRecorder::new();
    recorder.start("c1/1", "read", &json_object(r#"{"path":"a.txt"}"#), 0.0);
    assert_snapshot(
        recorder.snapshot(),
        &case(&fixture, "unfinished")["snapshot"],
        "unfinished",
    );

    // `complete: false` is the load-bearing part: a reader must not treat a partial record as whole.
    let snapshot = recorder.snapshot().expect("a record");
    assert!(!snapshot.complete);
    assert_eq!(
        snapshot.calls[0].status,
        dpi_ai_core::NestedToolCallStatus::Unfinished
    );
}

#[test]
fn per_call_arguments_over_the_limit_are_replaced_by_their_size() {
    let fixture = fixture();
    let recorded = case(&fixture, "per-call-limit");
    let limit = fixture["limits"]["maxArgumentBytesPerCall"]
        .as_u64()
        .expect("the per-call limit") as usize;

    let recorder = NestedCallRecorder::new();
    let big = "x".repeat(limit + 100);
    let record = recorder.start(
        "c1/1",
        "write",
        &json_object(&serde_json::json!({ "content": big }).to_string()),
        0.0,
    );
    recorder.finish(record, false, "", 0.0);
    assert_snapshot(recorder.snapshot(), &recorded["snapshot"], "per-call-limit");

    // The size is recorded, which is the difference between a visible truncation and a silent one.
    let snapshot = recorder.snapshot().expect("a record");
    assert!(
        snapshot.calls[0].arguments.is_none(),
        "the arguments are dropped when over the limit"
    );
    assert!(
        snapshot.calls[0].arguments_bytes.is_some(),
        "the dropped arguments' size is recorded"
    );
}

#[test]
fn total_arguments_over_the_limit_are_dropped_after_the_first() {
    let fixture = fixture();
    let recorded = case(&fixture, "total-limit");

    let recorder = NestedCallRecorder::new();
    let chunk = "y".repeat(12 * 1024);
    for index in 0..4 {
        let record = recorder.start(
            &format!("c1/{}", index + 1),
            "write",
            &json_object(&serde_json::json!({ "content": chunk }).to_string()),
            0.0,
        );
        recorder.finish(record, false, "", 0.0);
    }
    assert_snapshot(recorder.snapshot(), &recorded["snapshot"], "total-limit");

    // The first two fit the total, the rest are dropped: the running total is what decides, so the
    // boundary is not "which call" but "how many bytes so far".
    let snapshot = recorder.snapshot().expect("a record");
    assert!(!snapshot.complete);
    let kept = snapshot
        .calls
        .iter()
        .filter(|call| call.arguments.is_some())
        .count();
    let recorded_kept = recorded["snapshot"]["calls"]
        .as_array()
        .expect("calls")
        .iter()
        .filter(|call| !call["arguments"].is_null())
        .count();
    assert_eq!(kept, recorded_kept, "different calls kept their arguments");
}

#[test]
fn calls_past_the_count_limit_are_dropped() {
    let fixture = fixture();
    let recorded = case(&fixture, "count-limit");
    let limit = fixture["limits"]["maxCalls"]
        .as_u64()
        .expect("the call limit") as usize;

    let recorder = NestedCallRecorder::new();
    let mut recorded_calls = 0usize;
    for index in 0..=limit {
        let record = recorder.start(
            &format!("c1/{}", index + 1),
            "read",
            &json_object(r#"{"path":"a"}"#),
            0.0,
        );
        if record.is_some() {
            recorded_calls += 1;
        }
        recorder.finish(record, false, "", 0.0);
    }
    assert_eq!(
        recorded_calls,
        recorded["recordedCalls"].as_u64().expect("a count") as usize,
        "a different number of calls was accepted"
    );
    assert_snapshot(recorder.snapshot(), &recorded["snapshot"], "count-limit");

    let snapshot = recorder.snapshot().expect("a record");
    assert_eq!(snapshot.calls.len(), limit, "the record is capped");
    assert!(
        !snapshot.complete,
        "a dropped call makes the record incomplete"
    );
}

#[test]
fn usage_is_summed_across_every_nested_result() {
    let fixture = fixture();
    let recorded = case(&fixture, "usage");

    let recorder = NestedCallRecorder::new();
    let usage = |input: f64| Usage {
        input: JsNumber::new(input),
        output: JsNumber::new(2.0),
        cache_read: JsNumber::new(3.0),
        cache_write: JsNumber::new(4.0),
        cache_write1h: None,
        reasoning: None,
        total_tokens: JsNumber::new(input + 9.0),
        cost: UsageCost::default(),
        extra: Extra::new(),
    };
    let first = recorder.start("c1/1", "read", &json_object("{}"), 0.0);
    recorder.finish(first, false, "", 0.0);
    recorder.add_usage(&usage(10.0));
    let second = recorder.start("c1/2", "read", &json_object("{}"), 0.0);
    recorder.finish(second, false, "", 0.0);
    recorder.add_usage(&usage(20.0));

    assert_snapshot(recorder.snapshot(), &recorded["snapshot"], "usage");
    let total = recorder.total_usage().expect("a total");
    let expected = &recorded["totalUsage"];
    for (name, actual) in [
        ("input", total.input.get()),
        ("output", total.output.get()),
        ("cacheRead", total.cache_read.get()),
        ("cacheWrite", total.cache_write.get()),
        ("totalTokens", total.total_tokens.get()),
    ] {
        assert_eq!(
            actual,
            expected[name].as_f64().expect("a recorded number"),
            "the summed {name} differs"
        );
    }
}

// -------------------------------------------------------------------------------------------------
// The export.
// -------------------------------------------------------------------------------------------------

/// A temp directory that removes itself.
struct TempDir(String);

impl TempDir {
    fn new(name: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("dpi-export-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("a temp directory is creatable");
        Self(base.to_string_lossy().into_owned())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A clock pinned to the recorded instant, so the header and the entries it follows agree.
///
/// The original reads the wall clock for both in the same millisecond, which is why its export's header
/// and its first append share a timestamp string. A port that pinned only the header would compare two
/// different strings and look wrong for a reason that is not a bug.
struct FixedClock {
    now_ms: f64,
    /// A counter behind `short_id`, because entries are keyed by id: a constant id collapses the
    /// session's entries onto one and the branch walk never terminates.
    next: std::sync::atomic::AtomicUsize,
}

impl SessionClock for FixedClock {
    fn now_ms(&self) -> f64 {
        self.now_ms
    }

    fn new_session_id(&self) -> String {
        "export-session".to_owned()
    }

    fn short_id(&self) -> String {
        let n = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        format!("fixed{n:03}")
    }

    fn full_id(&self) -> String {
        let n = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        format!("fixed-id-{n:03}")
    }
}

/// A store over a temp directory with the recorded session id.
fn store(dir: &TempDir) -> SessionManager {
    SessionManager::create(
        "/tmp/dpi-oracle-project",
        Some(&dir.0),
        NewSessionOptions {
            id: Some("export-session".to_owned()),
            parent_session: None,
        },
        std::sync::Arc::new(FixedClock {
            now_ms: HEADER_MS,
            next: std::sync::atomic::AtomicUsize::new(0),
        }),
        PathPlatform::Posix,
        &dir.0,
    )
}

/// The recorded members of each line, with ids and stamps replaced by markers.
///
/// The export's ids and stamps are generated on both sides, so the comparison is of structure: which
/// entries appear, in what order, with what parent. A positional marker is applied in first-sighting
/// order, which is the order the walk emitted them.
fn normalize(text: &str) -> Vec<Value> {
    let mut ids: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    let entries: Vec<Value> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("each line is JSON"))
        .collect();

    for entry in &entries {
        let is_header = entry.get("type").and_then(Value::as_str) == Some("session");
        if !is_header {
            if let Some(id) = entry.get("id").and_then(Value::as_str) {
                if !ids.contains_key(id) {
                    let marker = format!("<id{}>", ids.len());
                    ids.insert(id.to_owned(), marker);
                }
            }
        }
    }

    entries
        .iter()
        .map(|entry| {
            let is_header = entry.get("type").and_then(Value::as_str) == Some("session");
            let mut out = serde_json::Map::new();
            for (key, value) in entry.as_object().expect("an entry is an object") {
                let replaced = match (key.as_str(), value) {
                    ("id", Value::String(_)) if is_header => Value::String("<session>".to_owned()),
                    ("id", Value::String(id)) => ids
                        .get(id)
                        .cloned()
                        .map(Value::String)
                        .unwrap_or_else(|| value.clone()),
                    ("parentId", Value::String(id)) => ids
                        .get(id)
                        .cloned()
                        .map(Value::String)
                        .unwrap_or_else(|| value.clone()),
                    // Entry stamps collapse to one marker: the original stamps with the wall clock at
                    // append time, so which entries share a string is an artifact of how fast the run
                    // was, not a decision `session-export.ts` makes. The `parentId` chain is.
                    ("timestamp", Value::String(_)) => Value::String("<ts>".to_owned()),
                    _ => value.clone(),
                };
                out.insert(key.clone(), replaced);
            }
            Value::Object(out)
        })
        .collect()
}

#[test]
fn the_recorder_limits_are_the_originals() {
    let fixture = fixture();
    let limits = &fixture["limits"];
    let ours = dpi_coding_agent::core::nested_tool_calls::NESTED_CALL_LIMITS;
    assert_eq!(
        ours.max_calls,
        limits["maxCalls"].as_u64().expect("a count") as usize
    );
    assert_eq!(
        ours.max_argument_bytes_per_call,
        limits["maxArgumentBytesPerCall"].as_u64().expect("a size") as usize
    );
    assert_eq!(
        ours.max_argument_bytes_total,
        limits["maxArgumentBytesTotal"].as_u64().expect("a size") as usize
    );
    assert_eq!(
        ours.max_error_chars,
        limits["maxErrorChars"].as_u64().expect("a size") as usize
    );
}

#[test]
fn an_exported_branch_is_the_recorded_file() {
    let fixture = fixture();
    let exports = fixture["exports"].as_array().expect("exports is an array");
    let recorded = |name: &str| {
        exports
            .iter()
            .find(|case| case["name"] == name)
            .unwrap_or_else(|| panic!("the fixture records {name}"))
            .clone()
    };
    // The export reads the same clock the store appends from, which is why the header and a
    // model-change entry recorded in the same millisecond share one stamp string.
    let at_ms = HEADER_MS;

    // An empty session: just the header, which is what makes an export of nothing a valid file.
    let dir = TempDir::new("empty");
    let manager = store(&dir);
    let text = serialize_session_branch(&manager, at_ms, None);
    assert_eq!(
        normalize(&text),
        normalize(recorded("empty")["text"].as_str().expect("recorded text")),
        "an empty export is just the header"
    );

    // A conversation: the header, then each entry re-chained from it.
    let dir = TempDir::new("conversation");
    let manager = store(&dir);
    manager.append_message(
        dpi_ai_core::JsonValue::parse(
            r#"{"role":"user","content":[{"type":"text","text":"hi"}],"timestamp":1767323045678}"#,
        )
        .expect("JSON"),
    );
    manager.append_model_change("anthropic", "claude-opus-4-7");
    manager.append_message(
        dpi_ai_core::JsonValue::parse(
            r#"{"role":"assistant","content":[{"type":"text","text":"hello"}],"provider":"anthropic","model":"claude-opus-4-7","timestamp":1767323045678}"#,
        )
        .expect("JSON"),
    );
    let text = serialize_session_branch(&manager, at_ms, None);
    let actual = normalize(&text);
    let expected = normalize(
        recorded("conversation")["text"]
            .as_str()
            .expect("recorded text"),
    );
    assert_eq!(actual.len(), expected.len(), "a different number of lines");
    for (index, (actual, expected)) in actual.iter().zip(expected.iter()).enumerate() {
        assert_eq!(
            actual, expected,
            "line {index} differs from the original's export"
        );
    }
    // The first entry is the export's root, not the live session's parent.
    assert_eq!(actual[1]["parentId"], Value::Null);
}

#[test]
fn an_export_is_the_branch_at_the_leaf_not_the_whole_file() {
    let fixture = fixture();
    let recorded = fixture["exports"]
        .as_array()
        .expect("exports is an array")
        .iter()
        .find(|case| case["name"] == "branch")
        .expect("the branch case is recorded")
        .clone();

    let dir = TempDir::new("branch");
    let manager = store(&dir);
    let at_ms = HEADER_MS;
    let first = manager.append_message(
        dpi_ai_core::JsonValue::parse(
            r#"{"role":"user","content":[{"type":"text","text":"first"}],"timestamp":1767323045678}"#,
        )
        .expect("JSON"),
    );
    manager.append_message(
        dpi_ai_core::JsonValue::parse(
            r#"{"role":"assistant","content":[{"type":"text","text":"abandoned"}],"provider":"anthropic","model":"claude-opus-4-7","timestamp":1767323045678}"#,
        )
        .expect("JSON"),
    );
    manager.branch_to(&first).expect("the target exists");
    manager.append_message(
        dpi_ai_core::JsonValue::parse(
            r#"{"role":"user","content":[{"type":"text","text":"second branch"}],"timestamp":1767323045678}"#,
        )
        .expect("JSON"),
    );

    let text = serialize_session_branch(&manager, at_ms, None);
    let actual = normalize(&text);
    let expected = normalize(recorded["text"].as_str().expect("recorded text"));
    assert_eq!(
        actual.len(),
        expected.len(),
        "the export holds the branch, not the abandoned reply"
    );
    assert_eq!(actual.len(), 3, "a header and two entries");
}

#[test]
fn the_trailing_entries_hook_appends_after_the_branch() {
    let fixture = fixture();
    let recorded = fixture["exports"]
        .as_array()
        .expect("exports is an array")
        .iter()
        .find(|case| case["name"] == "trailing")
        .expect("the trailing case is recorded")
        .clone();

    let dir = TempDir::new("trailing");
    let manager = store(&dir);
    let at_ms = HEADER_MS;
    manager.append_message(
        dpi_ai_core::JsonValue::parse(
            r#"{"role":"user","content":[{"type":"text","text":"hi"}],"timestamp":1767323045678}"#,
        )
        .expect("JSON"),
    );

    let trailing = |parent: Option<&str>, timestamp: &str| {
        vec![
            dpi_ai_core::JsonValue::parse(
                &serde_json::json!({
                    "type": "custom",
                    "id": "trailing-1",
                    "parentId": parent,
                    "timestamp": timestamp,
                    "customType": "export",
                    "data": { "n": 1 },
                })
                .to_string(),
            )
            .expect("JSON"),
        ]
    };
    let text = serialize_session_branch(&manager, at_ms, Some(&trailing));
    let actual = normalize(&text);
    let expected = normalize(recorded["text"].as_str().expect("recorded text"));
    assert_eq!(actual.len(), expected.len(), "a different number of lines");

    // The appended record is chained onto the branch's last entry, which is what keeps the file a
    // single tree rather than two.
    let custom = actual.last().expect("the trailing record");
    assert_eq!(
        custom.get("customType").and_then(Value::as_str),
        Some("export")
    );
    assert!(
        custom
            .get("parentId")
            .map(Value::is_string)
            .unwrap_or(false),
        "the trailing record is chained onto the branch"
    );
}

#[test]
fn a_written_export_lands_at_the_caller_s_path() {
    let fixture = fixture();
    let recorded = &fixture["written"];
    let dir = TempDir::new("write");
    let manager = store(&dir);
    let at_ms = HEADER_MS;
    manager.append_message(
        dpi_ai_core::JsonValue::parse(
            r#"{"role":"user","content":[{"type":"text","text":"hi"}],"timestamp":1767323045678}"#,
        )
        .expect("JSON"),
    );

    let target = format!("{}/out.jsonl", dir.0);
    let written = dpi_coding_agent::core::session_export::export_session_to_jsonl(
        &manager,
        Some(&target),
        at_ms,
        &dir.0,
        None,
    )
    .expect("the export is written");

    assert_eq!(
        written.ends_with(".jsonl"),
        recorded["endsWithJsonl"].as_bool().expect("a flag")
    );
    assert_eq!(
        written.ends_with("out.jsonl"),
        recorded["isCallerChosen"].as_bool().expect("a flag"),
        "the caller's path wins over the generated name"
    );
    let text = std::fs::read_to_string(&written).expect("the file is readable");
    assert_eq!(
        normalize(&text),
        normalize(recorded["text"].as_str().expect("recorded text")),
        "the written file differs from the original's"
    );
}

/// A `JsonObject` from JSON text.
fn json_object(text: &str) -> JsonObject {
    match dpi_ai_core::JsonValue::parse(text).expect("the probe JSON parses") {
        dpi_ai_core::JsonValue::Object(object) => object,
        other => panic!("expected an object, got {other:?}"),
    }
}
