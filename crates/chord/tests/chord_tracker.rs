// Differential tests for the copy-on-write tracker against the original TypeScript package.
//
// The fixture is produced by `tools/suites/chord_tracker.mjs`, which imports the real
// `packages/chord/src/delta/tracker.ts` under Node 26 and drives it through short scripted sequences,
// recording for every step the ops it emitted, the value it materialized, the revision after adopting and
// whether it threw. Nothing in it was written by hand.
//
// Each script is replayed here step by step against the port, and every recorded field is compared, so a
// disagreement names the script and the step rather than only "differs".
//
// Regenerate (from `packages/chord`, whose `node_modules` resolves `@earendil-works/pi-schema`):
//
//   node --conditions=source /home/malachi/rust-dpi/tools/suites/chord_tracker.mjs \
//     > /home/malachi/rust-dpi/crates/chord/tests/fixtures/chord_tracker.json

use chord::delta::{Draft, Op, Prepared, Seg, Tracker, TrackerError};
use chord::json::JsonValue;
use serde_json::Value as Json;

fn fixture() -> Json {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/chord_tracker.json"
    );
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

/// A fixture value as Chord's JSON value type, which the tracker reads and writes.
///
/// The fixture carries every value the tracker produced as `JSON.stringify` wrote it, because a
/// `serde_json` object is a sorted map: reading it back as a value would decide JavaScript property order
/// by key name. A string always parses as the value it holds; anything else is a small input (a number, a
/// boolean, a path segment) that serializes to itself.
fn value(json: &Json) -> JsonValue {
    let text = match json {
        Json::String(text) => text.clone(),
        other => serde_json::to_string(other).expect("the fixture is JSON"),
    };
    dpi_schema::json::parse(&text).unwrap_or_else(|error| panic!("parse {text:?}: {error}"))
}

/// A step's write value: a `set` value, or one item of a `push` or a `splice`.
fn step_value(json: &Json) -> JsonValue {
    value(json)
}

/// A JSON value as text, so a difference names both sides in one line.
fn text(value: &JsonValue) -> String {
    dpi_schema::json::stringify(value)
}

fn path_of(json: &Json) -> Vec<Seg> {
    json.as_array()
        .map(|segments| {
            segments
                .iter()
                .map(|segment| match segment.as_u64() {
                    Some(index) => Seg::Index(index),
                    None => Seg::Key(segment.as_str().expect("a key").to_string()),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn items(json: &Json) -> Vec<JsonValue> {
    json.as_array()
        .unwrap_or_else(|| panic!("items is an array: {json}"))
        .iter()
        .map(step_value)
        .collect()
}

/// The fixture's ops text as Chord's ops, so a recorded op is compared by value.
///
/// The text is parsed by `dpi_schema`, not `serde_json`, so an op payload's object keys keep JavaScript's
/// order: a `["s", [...], {"b":1,"a":2}]` set must compare equal to the port's, not to a reordered copy.
fn ops(json: &Json) -> Vec<Op> {
    let text = json.as_str().expect("the recorded ops are JSON text");
    let parsed = dpi_schema::json::parse(text)
        .unwrap_or_else(|error| panic!("parse recorded ops {text:?}: {error}"));
    parsed.items().iter().map(op).collect()
}

fn op(tuple: &JsonValue) -> Op {
    let entries = tuple.items();
    let verb = entries[0].as_str().expect("an op names its verb");
    match verb {
        "r" => Op::Replace(entries[1].clone()),
        "s" => Op::Set(path_of_value(&entries[1]), entries[2].clone()),
        "d" => Op::Delete(path_of_value(&entries[1])),
        "a" => Op::Append(
            path_of_value(&entries[1]),
            entries[2].as_str().expect("a text").to_string(),
        ),
        "t" => Op::Trim(path_of_value(&entries[1]), count(&entries[2])),
        "p" => Op::Patch {
            path: path_of_value(&entries[1]),
            index: count(&entries[2]),
            delete: count(&entries[3]),
            items: entries[4].items().to_vec(),
        },
        "m" => Op::Move {
            path: path_of_value(&entries[1]),
            permutation: entries[2].items().iter().map(count).collect(),
        },
        other => panic!("unknown verb {other}"),
    }
}

/// A non-negative integer from a JSON value.
fn count(value: &JsonValue) -> u64 {
    match value {
        JsonValue::Number(number) => *number as u64,
        other => panic!("a count is a number: {other:?}"),
    }
}

/// A path from a JSON value: a string segment is a key, anything else an index.
fn path_of_value(path: &JsonValue) -> Vec<Seg> {
    path.items()
        .iter()
        .map(|segment| match segment {
            JsonValue::Number(index) => Seg::Index(*index as u64),
            JsonValue::String(key) => Seg::Key(key.to_string()),
            other => panic!("a path segment is a key or an index: {other:?}"),
        })
        .collect()
}

/// One write the fixture asks for.
fn write(draft: &mut Draft, step: &Json) -> Result<(), TrackerError> {
    let path = path_of(&step["path"]);
    match step["op"].as_str().expect("a write op") {
        "set" => draft.set(&path, step_value(&step["value"])),
        "delete" => draft.delete(&path),
        "appendText" => draft.append_text(&path, step["text"].as_str().expect("a text")),
        "push" => draft.push(&path, items(&step["items"])),
        "splice" => draft.splice(
            &path,
            step["start"].as_i64().expect("a start"),
            step["delete"].as_i64().expect("a delete count"),
            items(&step["items"]),
        ),
        other => panic!("unknown write op {other}"),
    }
}

fn writes(draft: &mut Draft, step: &Json) -> Result<(), TrackerError> {
    for write_step in step["writes"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        write(draft, write_step)?;
    }
    Ok(())
}

/// What one replayed step produced: the ops it emitted if any, and whether it refused.
struct Outcome {
    ops: Option<Vec<Op>>,
    value: Option<JsonValue>,
    error: Option<TrackerError>,
}

/// Replays the step at `index` of a script against `tracker`, with `held` as the prepared change the
/// script keeps between steps.
fn replay(tracker: &mut Tracker, step: &Json, held: &mut Option<Prepared>) -> Outcome {
    match step["kind"].as_str().expect("a step kind") {
        "commit" => step_change(tracker, step, |tracker, prepared| {
            tracker.adopt(prepared).expect("the fixture adopted it");
        }),
        "hold" => {
            let mut change = tracker.begin_change();
            let written = writes(change.draft(), step);
            match written.and_then(|()| change.prepare()) {
                Ok(prepared) => {
                    let outcome = Outcome {
                        ops: Some(prepared.ops().to_vec()),
                        value: Some(prepared.value().clone()),
                        error: None,
                    };
                    *held = Some(prepared);
                    outcome
                }
                Err(error) => Outcome {
                    ops: None,
                    value: None,
                    error: Some(error),
                },
            }
        }
        "adoptHeld" => match held.take() {
            Some(prepared) => match tracker.adopt(&prepared) {
                Ok(()) => Outcome {
                    ops: None,
                    value: None,
                    error: None,
                },
                Err(error) => {
                    *held = Some(prepared);
                    Outcome {
                        ops: None,
                        value: None,
                        error: Some(error),
                    }
                }
            },
            None => panic!("adoptHeld with nothing held"),
        },
        "abort" => {
            let mut change = tracker.begin_change();
            let written = writes(change.draft(), step);
            match written {
                Ok(()) => {
                    change.abort();
                    Outcome {
                        ops: None,
                        value: None,
                        error: None,
                    }
                }
                Err(error) => Outcome {
                    ops: None,
                    value: None,
                    error: Some(error),
                },
            }
        }
        "abortHeld" => {
            if let Some(prepared) = held.as_mut() {
                prepared.abort();
            }
            Outcome {
                ops: None,
                value: None,
                error: None,
            }
        }
        "replace" => {
            let prepared = tracker.prepare_replace(step_value(&step["value"]));
            let outcome = Outcome {
                ops: Some(prepared.ops().to_vec()),
                value: Some(prepared.value().clone()),
                error: None,
            };
            if step["adopt"].as_bool().unwrap_or(true) {
                tracker.adopt(&prepared).expect("the fixture adopted it");
            }
            outcome
        }
        "value" => Outcome {
            ops: None,
            value: Some(tracker.value().clone()),
            error: None,
        },
        "writeAfterSettle" => {
            let mut change = tracker.begin_change();
            let written = writes(change.draft(), step);
            let prepared = written.and_then(|()| change.prepare());
            let _prepared = prepared.expect("the first write and prepare succeed");
            // The draft is settled, so the second write must refuse. The change is not adopted: the
            // fixture records the revision it leaves behind.
            match write(change.draft(), &step["then"]) {
                Ok(()) => Outcome {
                    ops: None,
                    value: None,
                    error: None,
                },
                Err(error) => Outcome {
                    ops: None,
                    value: None,
                    error: Some(error),
                },
            }
        }
        other => panic!("unknown step kind {other}"),
    }
}

/// A commit: open, write, prepare, adopt.
fn step_change(
    tracker: &mut Tracker,
    step: &Json,
    adopt: impl FnOnce(&mut Tracker, &Prepared),
) -> Outcome {
    let mut change = tracker.begin_change();
    let written = writes(change.draft(), step);
    match written.and_then(|()| change.prepare()) {
        Ok(prepared) => {
            let outcome = Outcome {
                ops: Some(prepared.ops().to_vec()),
                value: Some(prepared.value().clone()),
                error: None,
            };
            adopt(tracker, &prepared);
            outcome
        }
        Err(error) => Outcome {
            ops: None,
            value: None,
            error: Some(error),
        },
    }
}

#[test]
fn the_tracker_reproduces_every_recorded_script() {
    let fixture = fixture();
    let scripts = fixture["scripts"].as_array().expect("scripts");
    assert!(!scripts.is_empty(), "the fixture records scripts");
    let mut checked = 0;
    for script in scripts {
        let name = script["name"].as_str().expect("a name");
        let mut tracker = Tracker::track(value(&script["initial"]));
        let mut held: Option<Prepared> = None;
        let steps = script["steps"].as_array().expect("steps");
        let records = script["records"].as_array().expect("records");
        // The fixture appends one closing record for the final tracked value.
        assert_eq!(records.len(), steps.len() + 1, "{name} records every step");
        for (index, step) in steps.iter().enumerate() {
            let record = &records[index];
            let context = format!("{name} step {index}: {}", step["kind"]);
            let outcome = replay(&mut tracker, step, &mut held);
            let expected_error = record["error"].as_str();
            assert_eq!(
                outcome.error.as_ref().map(TrackerError::code),
                expected_error,
                "{context}: error"
            );
            if let Some(expected) = record.get("ops").filter(|value| !value.is_null()) {
                let actual = outcome
                    .ops
                    .unwrap_or_else(|| panic!("{context}: no ops emitted"));
                assert_eq!(actual, ops(expected), "{context}: ops");
            }
            if let Some(expected) = record.get("value").filter(|value| !value.is_null()) {
                let actual = outcome
                    .value
                    .unwrap_or_else(|| panic!("{context}: no value materialized"));
                assert_eq!(text(&actual), text(&value(expected)), "{context}: value");
            }
            assert_eq!(
                record["revision"].as_u64().expect("a revision"),
                tracker.revision(),
                "{context}: revision"
            );
            checked += 1;
        }
        let final_record = &records[steps.len()];
        assert_eq!(
            text(tracker.value()),
            text(&value(&final_record["value"])),
            "{name}: final value"
        );
        assert_eq!(
            final_record["revision"].as_u64().expect("a revision"),
            tracker.revision(),
            "{name}: final revision"
        );
    }
    // A suite that recorded almost nothing would pass against almost any port: assert the fixture drives
    // a real sequence of steps, not one empty script.
    assert!(checked >= 80, "the fixture drives enough steps: {checked}");
}
