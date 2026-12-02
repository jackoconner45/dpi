// `JSON.stringify(value, null, 1)` for the llama.cpp state rendering.
//
// Measured: the original's `renderState` is `State:\n${JSON.stringify(state, null, 1)}`, which
// indents with ONE space per level. The shared printer's default is two, so the indent is a
// parameter rather than a second printer.

use dpi_ai_core::json::JsonValue;
use dpi_ai_core::json_pretty::{to_json_pretty_text, to_json_pretty_text_indented};

#[test]
fn one_space_per_level_matches_the_original() {
    let value = JsonValue::parse(r#"{"a":1,"b":{"c":[1,2]}}"#).expect("parses");
    assert_eq!(
        to_json_pretty_text_indented(&value, 1),
        "{\n \"a\": 1,\n \"b\": {\n  \"c\": [\n   1,\n   2\n  ]\n }\n}"
    );
}

#[test]
fn the_default_is_still_two_spaces() {
    let value = JsonValue::parse(r#"{"a":1}"#).expect("parses");
    assert_eq!(to_json_pretty_text(&value), "{\n  \"a\": 1\n}");
}
