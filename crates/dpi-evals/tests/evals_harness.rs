// The `vitest-evals` normalizers `packages/evals/src/harness.ts` hands its results to, mirrored in
// `crates/dpi-evals/src/harness.rs`.
//
// Expectations come from `tests/fixtures/evals_harness.json`, recorded from the real `vitest-evals`:
//
//   node tools/suites/evals_harness.mjs crates/dpi-evals/tests/fixtures/evals_harness.json

mod support;

/// A `serde_json` value as dpi-ai-core's `JsonValue`, the shape the port mirrors.
fn json_value(value: &Value) -> JsonValue {
    serde_json::from_value(value.clone()).expect("the fixture holds JSON")
}

use dpi_ai_core::{JsonObject, JsonValue};
use dpi_evals::harness::{
    SimpleHarnessResult, normalize_harness_run, normalize_metadata, normalize_record, to_json_value,
};
use serde_json::Value;
use support::fixture;

#[test]
fn normalize_record_and_to_json_value_pass_objects_through() {
    let fixture = fixture("evals_harness.json");
    for case in fixture["normalize_record"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let value = json_value(&case["value"]);
        assert_eq!(
            serde_json::to_value(normalize_record(&value)).unwrap(),
            case["normalized"],
            "{name}"
        );
        assert_eq!(to_json_value(&value), value, "{name}");
        let metadata =
            normalize_metadata(&value).map(|object| serde_json::to_value(object).unwrap());
        assert_eq!(metadata.unwrap_or(Value::Null), case["metadata"], "{name}");
    }
}

#[test]
fn normalize_harness_run_matches_the_original() {
    let fixture = fixture("evals_harness.json");
    for case in fixture["normalize_harness_run"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        // `result` holds the fields a `SimpleHarnessResult` carries; `errors` are JSON objects
        // upstream and plain strings here, which `vitest-evals` keeps either way.
        let result: SimpleHarnessResult = serde_json::from_value(case["result"].clone())
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        let expected = &case["run"];
        match (
            normalize_harness_run(&result),
            expected["ok"].as_bool().unwrap(),
        ) {
            (Ok(run), true) => {
                assert_eq!(
                    serde_json::to_value(&run).expect("run serializes"),
                    expected["value"],
                    "{name}"
                );
            }
            (Err(error), false) => {
                assert_eq!(
                    error.0,
                    expected["error"]["message"].as_str().unwrap(),
                    "{name}"
                );
            }
            (Ok(_), false) => panic!("{name}: normalized, expected a refusal"),
            (Err(error), true) => panic!("{name}: refused {error}, expected a run"),
        }
    }
}

#[test]
fn the_usage_and_metadata_fields_survive_normalization() {
    let fixture = fixture("evals_harness.json");
    let case = &fixture["normalize_harness_run"][0];
    let result: SimpleHarnessResult = serde_json::from_value(case["result"].clone()).unwrap();
    let run = normalize_harness_run(&result).expect("normalize");
    let expected = &case["run"]["value"];
    assert_eq!(
        Value::from(run.session.provider.clone()),
        expected["session"]["provider"]
    );
    assert_eq!(
        Value::from(run.session.model.clone()),
        expected["session"]["model"]
    );
    assert_eq!(
        serde_json::to_value(&run.usage).unwrap(),
        expected["usage"],
        "usage"
    );
    assert_eq!(
        serde_json::to_value(&run.timings).unwrap(),
        expected["timings"],
        "timings"
    );
    assert_eq!(
        serde_json::to_value(&run.artifacts).unwrap(),
        expected["artifacts"],
        "artifacts"
    );
    assert_eq!(
        serde_json::to_value(&run.session.metadata).unwrap(),
        expected["session"]["metadata"],
        "metadata"
    );
    assert_eq!(run.errors, Vec::<JsonObject>::new());
}
