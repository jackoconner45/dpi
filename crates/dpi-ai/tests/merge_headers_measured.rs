// `mergeHeaders`, against rows recorded from the real `models.ts`.
//
// `tests/fixtures/merge_headers.json` is the output of the original's own `mergeHeaders` for six
// pairs of inputs. The key **order** is the point, not just the values: an override is deleted and
// re-assigned, so it moves to the end rather than keeping its position.
//
// This is the detail I got wrong first. I assumed copying the base and assigning in place would keep
// a replaced name where it was; the measurement showed `["keep","Content-Type"]`, not
// `["Content-Type","keep"]`, because a JS `delete` followed by an assignment appends.
//
// Order matters downstream: the adapter header records are compared as text, so a merge that reorders
// produces a different request signature.
//
// The fixture is read through this crate's order-preserving `JsonValue`. `serde_json::Value` would be
// wrong: its object is a `BTreeMap`, so it sorts every key and destroys the recorded order before the
// comparison - the same trap that once made an oracle look like a port bug.

use dpi_ai::dispatch::merge_headers;
use dpi_ai_core::json::{JsonValue, OrderedMap};

fn fixture() -> JsonValue {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/merge_headers.json"
    );
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"));
    JsonValue::parse(&text).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

/// An input map from the fixture, or `None` for a recorded `undefined`.
fn input(value: Option<&JsonValue>) -> Option<OrderedMap<Option<String>>> {
    let object = value?.as_object()?;
    let mut map = OrderedMap::new();
    for (name, entry) in object.iter() {
        map.insert(name.to_string(), entry.as_str().map(str::to_string));
    }
    Some(map)
}

#[test]
fn every_recorded_merge_matches_including_key_order() {
    let recorded = fixture();
    let cases = recorded.as_array().expect("a list of cases");
    assert_eq!(cases.len(), 6, "the six recorded cases");
    for case in cases {
        let label = case
            .get("label")
            .and_then(JsonValue::as_str)
            .expect("a label");
        let base = input(case.get("base"));
        let overrides = input(case.get("override"));
        let merged = merge_headers(base.as_ref(), overrides.as_ref());

        let recorded_merged = case.get("merged");
        let names: Vec<String> = merged
            .as_ref()
            .map(|map| map.keys().map(str::to_string).collect())
            .unwrap_or_default();
        let expected_names: Vec<String> = recorded_merged
            .and_then(JsonValue::as_object)
            .map(|object| object.keys().map(str::to_string).collect())
            .unwrap_or_default();
        assert_eq!(names, expected_names, "key order for `{label}`");

        let values: Vec<Option<String>> = merged
            .as_ref()
            .map(|map| map.iter().map(|(_, value)| value.clone()).collect())
            .unwrap_or_default();
        let expected_values: Vec<Option<String>> = recorded_merged
            .and_then(JsonValue::as_object)
            .map(|object| {
                object
                    .iter()
                    .map(|(_, value)| value.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(values, expected_values, "values for `{label}`");
    }
}
