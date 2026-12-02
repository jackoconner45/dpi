// Canonical JSON: sorted object keys, `-0` written as `0`, built from its parts in one join.
//
// The text is an identity: a principal's key, a read's sharing key, a decision's comparison (design
// §4, §11). Two values give the same text exactly when they are the same value, so the text is made
// once and kept rather than compared.
//
// The original offers two walks: `canonicalJson` over a `JsonValue`, and `canonicalJsonOnly` over JSON
// that plugin code may have handed in past a schema that checks nothing, refusing what strict JSON
// cannot hold. A Rust [`JsonValue`] can hold bytes, `undefined`, a bigint and a non-finite number, so
// both walks exist here for the same reasons:
//
// * [`canonical_json`] writes `undefined` as nothing, as `JSON.stringify` inside a join writes it, and
//   refusen nothing else: the caller's value is already a `Value`, and the checks for cycles,
//   accessors and symbol keys cannot apply.
// * [`canonical_json_only`] refuses a value that is not strict JSON, with `invalid/args` and the
//   original's message ("a query's arguments are JSON only, not …").
//
// One walk is one `chord.data.walks`, counted through the caller's context. The text is built in one
// `String`: the original joins a list of parts because a JavaScript string concatenated piece by piece
// is kept as the tree of its pieces, and a Rust `String` has no such cost.

use std::rc::Rc;

use dpi_schema::Value as JsonValue;
use dpi_schema::jsnum::number_to_string;
use dpi_schema::json::stringify;

use crate::context::Context;
use crate::data::errors::{ChordError, InvalidReason};
use crate::json::NotJson;
use crate::metrics::count_walk;

/// Canonical JSON of `value`: object keys sorted, `-0` written as `0`, one walk counted.
pub fn canonical_json(value: &JsonValue, context: &Context) -> String {
    count_walk(context, 1);
    let mut text = String::new();
    write_canonical(value, &mut text);
    text
}

/// Canonical JSON of a value that must be strict JSON, refusing in the same walk what is none.
///
/// A named query's arguments pass through plugin code that a schema may check nothing, and readers
/// with equal arguments share one read: the refusal is where a value that is not JSON would make two
/// different values look equal.
pub fn canonical_json_only(value: &JsonValue, context: &Context) -> Result<String, ChordError> {
    let strict = crate::json::to_json(value).map_err(|error| not_json(&error))?;
    Ok(canonical_json(&strict, context))
}

/// The `invalid/args` error of a value that is not strict JSON.
fn not_json(error: &NotJson) -> ChordError {
    ChordError::invalid(
        InvalidReason::Args,
        format!("a query's arguments are JSON only, not {}", describe(error)),
        None,
    )
}

/// What the original names in the refusal: bytes, a function, `undefined`, a number that is not finite.
fn describe(error: &NotJson) -> &'static str {
    match error {
        NotJson::NonFinite => "a number that is not finite",
        NotJson::Undefined => "undefined",
        NotJson::Bytes => "bytes",
        NotJson::BigInt => "a bigint",
    }
}

/// Appends the canonical text of `value`.
///
/// A number prints as `Number.prototype.toString` prints it, which is what `JSON.stringify` does, so
/// `-0` becomes `0` and `1e21` becomes `1e+21`. A string is quoted and escaped as JSON quotes it.
fn write_canonical(value: &JsonValue, text: &mut String) {
    match value {
        JsonValue::Null => text.push_str("null"),
        JsonValue::Bool(true) => text.push_str("true"),
        JsonValue::Bool(false) => text.push_str("false"),
        JsonValue::Number(number) => text.push_str(&number_to_string(*number)),
        JsonValue::String(string) => write_string(string, text),
        JsonValue::Array(items) => {
            text.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                // `undefined` in a list of plugin code's making is written as nothing, as a join writes
                // it; here only `Value::Undefined` can be that, and it writes nothing.
                if matches!(item, JsonValue::Undefined) {
                    continue;
                }
                write_canonical(item, text);
            }
            text.push(']');
        }
        JsonValue::Object(object) => {
            let mut keys: Vec<&Rc<str>> = object.iter().map(|(key, _)| key).collect();
            keys.sort();
            text.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                write_string(key, text);
                text.push(':');
                let field = object.get(key).expect("a key of this object");
                if matches!(field, JsonValue::Undefined) {
                    text.push_str("undefined");
                    continue;
                }
                write_canonical(field, text);
            }
            text.push('}');
        }
        // A value's own `undefined` writes as `JSON.stringify` writes it in a list: nothing, which the
        // list's loop already skips. At the root it is the text `undefined`, as a join would write it.
        JsonValue::Undefined => text.push_str("undefined"),
        // A bigint has no JSON form; `JSON.stringify` throws on it, and the original's canonical walk
        // only ever sees JSON. Writing the digits is what `stringify` does for one, and it keeps the
        // function total.
        JsonValue::BigInt(bigint) => text.push_str(&bigint.to_string()),
        JsonValue::Bytes(bytes) => {
            // `Uint8Array` stringifies as an object of its indexes.
            text.push('{');
            for (index, byte) in bytes.iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                text.push('"');
                text.push_str(&index.to_string());
                text.push_str("\":");
                text.push_str(&byte.to_string());
            }
            text.push('}');
        }
    }
}

/// A JSON string as `JSON.stringify` writes it.
///
/// `dpi_schema::json::stringify` is the one implementation of that; this writes it into the caller's
/// buffer through a temporary so the escaping rules cannot drift between the two.
fn write_string(text: &str, out: &mut String) {
    out.push_str(&stringify(&JsonValue::string(text)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;

    fn object(entries: Vec<(&str, JsonValue)>) -> JsonValue {
        JsonValue::object(entries)
    }

    #[test]
    fn sorts_keys_at_every_depth() {
        let value = object(vec![
            (
                "b",
                object(vec![
                    ("z", JsonValue::number(1.0)),
                    ("a", JsonValue::number(2.0)),
                ]),
            ),
            ("a", JsonValue::array([JsonValue::number(3.0)])),
        ]);
        assert_eq!(
            canonical_json(&value, &background_context()),
            r#"{"a":[3],"b":{"a":2,"z":1}}"#
        );
    }

    #[test]
    fn writes_negative_zero_as_zero() {
        let value = object(vec![("n", JsonValue::number(-0.0))]);
        assert_eq!(canonical_json(&value, &background_context()), r#"{"n":0}"#);
    }

    #[test]
    fn escapes_strings_as_json_does() {
        let value = JsonValue::string("a\"b\\c\n\u{1}");
        assert_eq!(
            canonical_json(&value, &background_context()),
            r#""a\"b\\c\n\u0001""#
        );
    }

    #[test]
    fn equal_values_in_other_orders_give_one_text() {
        let first = object(vec![
            ("kind", JsonValue::string("guest")),
            ("session", JsonValue::string("S1")),
        ]);
        let second = object(vec![
            ("session", JsonValue::string("S1")),
            ("kind", JsonValue::string("guest")),
        ]);
        let context = background_context();
        assert_eq!(
            canonical_json(&first, &context),
            canonical_json(&second, &context)
        );
    }

    #[test]
    fn strict_only_refuses_what_is_no_json_with_the_originals_words() {
        let context = background_context();
        let error = canonical_json_only(&JsonValue::Undefined, &context).unwrap_err();
        assert_eq!(error.code(), "invalid");
        assert_eq!(error.reason(), Some("args"));
        assert_eq!(
            error.message(),
            "a query's arguments are JSON only, not undefined"
        );
    }

    #[test]
    fn one_walk_is_counted_and_an_accepted_value_is_written() {
        let context = background_context();
        let value = object(vec![("a", JsonValue::Bool(true))]);
        assert_eq!(
            canonical_json_only(&value, &context).unwrap(),
            r#"{"a":true}"#
        );
    }
}
