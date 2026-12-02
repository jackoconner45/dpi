// `JSON.stringify(value, null, 2)`: the indented JSON text `validateToolArguments` puts in its error.
//
// The validation error is read by a model, not a human, so the text has to match the original byte
// for byte: a two-space indent, the same `": "` separator, an empty object as `{}` and an empty
// array as `[]` on one line, and JavaScript's property order (integer-like keys first).
//
// `serde_json` has `to_string_pretty`, which is why this is not a general JSON printer: its output
// would go through `serde_json`'s own number formatting and key order, and this crate's contract is
// [`JsonValue`]'s (`JsNumber`'s number text, `JsonObject`'s property order). This walks the crate's
// value instead, so the indented form cannot disagree with the compact one.

use crate::json::JsonValue;

/// `JSON.stringify(value, null, 2)`.
#[must_use]
pub fn to_json_pretty_text(value: &JsonValue) -> String {
    to_json_pretty_text_indented(value, DEFAULT_INDENT)
}

/// `JSON.stringify(value, null, indent)` for an indent other than two.
///
/// The llama.cpp classifier renders its state with `JSON.stringify(state, null, 1)`, so the indent is
/// a parameter rather than a second printer: the nesting, separators and empty-container rules are
/// the same ones.
#[must_use]
pub fn to_json_pretty_text_indented(value: &JsonValue, indent: usize) -> String {
    let mut out = String::new();
    write_value_with(value, 0, &mut out, indent);
    out
}

/// Two spaces per level, as `JSON.stringify`'s third argument of `2` means. The default, used by
/// [`to_json_pretty_text`].
const DEFAULT_INDENT: usize = 2;

fn write_value_with(value: &JsonValue, depth: usize, out: &mut String, indent: usize) {
    match value {
        JsonValue::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline_with(depth + 1, out, indent);
                write_value_with(item, depth + 1, out, indent);
            }
            newline_with(depth, out, indent);
            out.push(']');
        }
        JsonValue::Object(object) => {
            if object.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (index, (key, item)) in object.iter_in_property_order().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline_with(depth + 1, out, indent);
                out.push_str(&JsonValue::String(key.to_string()).to_json_text());
                out.push_str(": ");
                write_value_with(item, depth + 1, out, indent);
            }
            newline_with(depth, out, indent);
            out.push('}');
        }
        // Scalars are the compact writer's job: `JsonValue`'s serialisation already matches
        // `JSON.stringify`'s number text and string escaping.
        _ => out.push_str(&value.to_json_text()),
    }
}

fn newline_with(depth: usize, out: &mut String, indent: usize) {
    out.push('\n');
    for _ in 0..depth * indent {
        out.push(' ');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pretty(text: &str) -> String {
        to_json_pretty_text(&JsonValue::parse(text).expect("parse"))
    }

    #[test]
    fn empty_containers_stay_on_one_line() {
        assert_eq!(
            pretty(r#"{"a":{},"b":[]}"#),
            "{\n  \"a\": {},\n  \"b\": []\n}"
        );
    }

    #[test]
    fn nesting_indents_two_spaces_per_level() {
        assert_eq!(
            pretty(r#"{"a":[1,{"b":"c"}]}"#),
            "{\n  \"a\": [\n    1,\n    {\n      \"b\": \"c\"\n    }\n  ]\n}"
        );
    }

    #[test]
    fn integer_like_keys_come_first() {
        assert_eq!(
            pretty(r#"{"b":1,"2":2,"a":3,"10":4}"#),
            "{\n  \"2\": 2,\n  \"10\": 4,\n  \"b\": 1,\n  \"a\": 3\n}"
        );
    }

    #[test]
    fn number_and_string_text_are_the_compact_ones() {
        assert_eq!(
            pretty("[3,0.000001,\"line\\nbreak\",null,true]"),
            "[\n  3,\n  0.000001,\n  \"line\\nbreak\",\n  null,\n  true\n]"
        );
    }
}
