// `JSON.stringify` for the values the host re-serializes: the return value a model is shown, and
// the tool arguments a host builds itself.
//
// Only the writer is needed. Everything that crosses the boundary as JSON is produced inside the
// VM by the prelude (which uses the engine's own `JSON.stringify`, bound before the script runs), so
// parsing happens there and never here. What is left is the reverse direction: a Rust-built
// `serde_json::Value` that a model reads, where the spelling has to be JavaScript's. Two rules
// differ from Rust's: a number prints as `Number::toString` (`1.0` is `1`, `1e21` is `1e+21`), and a
// string escapes the same character set with lowercase `\u00XX` for C0 controls.
//
// Object fields print in `serde_json`'s map order, which in this workspace is sorted by name; the
// engine keeps the script's insertion order. [`crate::Result::value_json`] exists so model-facing
// text can use the engine's original text instead.

use serde_json::Value;

use crate::js_number::number_to_string;

/// Compact `JSON.stringify(value)`.
pub fn stringify(value: &Value) -> String {
    let mut out = std::string::String::new();
    write_value(&mut out, value);
    out
}

/// `JSON.stringify(value, null, indent)` with `indent` spaces per level.
pub fn stringify_pretty(value: &Value, indent: usize) -> String {
    let mut out = std::string::String::new();
    write_pretty(&mut out, value, indent, 0);
    out
}

fn write_value(out: &mut std::string::String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&number_to_string(
            number.as_f64().expect("a JSON number is an f64"),
        )),
        Value::String(text) => write_string(out, text),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_value(out, item);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (index, (name, field)) in fields.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_string(out, name);
                out.push(':');
                write_value(out, field);
            }
            out.push('}');
        }
    }
}

fn write_pretty(out: &mut std::string::String, value: &Value, indent: usize, depth: usize) {
    let empty = match value {
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => true,
    };
    if empty {
        write_value(out, value);
        return;
    }
    match value {
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, indent, depth + 1);
                write_pretty(out, item, indent, depth + 1);
            }
            newline(out, indent, depth);
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (index, (name, field)) in fields.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, indent, depth + 1);
                write_string(out, name);
                out.push_str(": ");
                write_pretty(out, field, indent, depth + 1);
            }
            newline(out, indent, depth);
            out.push('}');
        }
        _ => write_value(out, value),
    }
}

fn newline(out: &mut std::string::String, indent: usize, depth: usize) {
    out.push('\n');
    for _ in 0..indent * depth {
        out.push(' ');
    }
}

/// `JSON.stringify`'s string escaping.
///
/// Non-ASCII is written as itself: JavaScript emits a well-formed UTF-16 string, and every
/// non-ASCII character this workspace handles has a UTF-8 spelling that both sides read back
/// identically. Lone surrogates cannot be represented in a Rust `str` and so cannot reach here.
fn write_string(out: &mut std::string::String, text: &str) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if (control as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", control as u32))
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn whole_floats_lose_their_trailing_zero() {
        assert_eq!(stringify(&json!(1.0)), "1");
        assert_eq!(stringify(&json!(1.5)), "1.5");
        assert_eq!(
            stringify(&json!([1.0, 2.5, null, true])),
            "[1,2.5,null,true]"
        );
    }

    #[test]
    fn huge_and_tiny_magnitudes_use_exponent_form() {
        assert_eq!(stringify(&json!(1e21)), "1e+21");
        assert_eq!(stringify(&json!(1e-7)), "1e-7");
    }

    #[test]
    fn strings_escape_like_javascript() {
        assert_eq!(
            stringify(&json!("a\"b\\c\nd\u{1}e")),
            r#""a\"b\\c\nd\u0001e""#
        );
    }

    #[test]
    fn indenting_keeps_empty_containers_on_one_line() {
        assert_eq!(
            stringify_pretty(&json!({"a": {}, "b": [], "c": 1}), 2),
            "{\n  \"a\": {},\n  \"b\": [],\n  \"c\": 1\n}"
        );
    }
}
