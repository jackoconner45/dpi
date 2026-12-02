// Strict JSON: the value type Chord hands around, copying it, and checking that a value is one.
//
// Chord's values are JSON plus `Uint8Array` leaves (design §3, "Values"). The value type is
// [`dpi_schema::Value`], the same type the schema validator reads: an object keeps JavaScript property
// order, a number prints as `Number.prototype.toString` prints it, and `stringify` writes what
// `JSON.stringify` writes. That is not a convenience: a contract's fingerprint is a hash of that text
// (design §27), so the text has to be JavaScript's.
//
// `Value` can also hold what strict JSON cannot - `undefined`, a bigint, bytes, a number that is not
// finite - because the schema package validates those for other packages. [`to_json`] is the check
// that a value is strict JSON, and every entry point that takes plugin data calls it where the
// original validated.
//
// The original's `copyJson` walks a JavaScript value and builds an alias-free tree, because JavaScript
// values are mutable references shared with their caller. A Rust [`Value`] is already an owned
// immutable tree (`Rc`-shared, so a clone shares structure and costs nothing per node), so copying is
// what the ownership model does and the only thing left to do is the check.

use std::fmt;

pub use dpi_schema::Object as JsonObject;
pub use dpi_schema::Value as JsonValue;

/// Why a value is not strict JSON.
///
/// The variants are the original's refusals. A Rust value cannot hold a cycle, a sparse array, an
/// accessor or a symbol key, so only these remain reachable; the messages keep the original's words
/// for the cases both can express, and name the value kind for the ones only Rust has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotJson {
    /// A value that is not finite, which `JSON.stringify` would write as `null`.
    NonFinite,
    /// JavaScript's `undefined`, which has no JSON form.
    Undefined,
    /// A byte string, which travels only in method arguments and results, never in state.
    Bytes,
    /// A bigint, which has no JSON form.
    BigInt,
}

impl fmt::Display for NotJson {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            NotJson::NonFinite => "Value contains a non-finite number and is not strict JSON",
            NotJson::Undefined => "Value contains undefined and is not strict JSON",
            NotJson::Bytes => "Value contains bytes and is not strict JSON",
            NotJson::BigInt => "Value contains a bigint and is not strict JSON",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for NotJson {}

/// `value` as strict JSON: a copy of the tree, or why it is not one.
///
/// Finite numbers, strings, booleans, null, arrays and objects only. The walk is a type test per node,
/// because everything else the original checks for (cycles, sparse arrays, accessors, symbol keys)
/// cannot be built here.
pub fn to_json(value: &JsonValue) -> Result<JsonValue, NotJson> {
    match value {
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::String(_) => Ok(value.clone()),
        JsonValue::Number(number) if number.is_finite() => Ok(value.clone()),
        JsonValue::Number(_) => Err(NotJson::NonFinite),
        JsonValue::Undefined => Err(NotJson::Undefined),
        JsonValue::BigInt(_) => Err(NotJson::BigInt),
        JsonValue::Bytes(_) => Err(NotJson::Bytes),
        JsonValue::Array(items) => {
            let mut checked = Vec::with_capacity(items.len());
            for item in items.iter() {
                checked.push(to_json(item)?);
            }
            Ok(JsonValue::array(checked))
        }
        JsonValue::Object(object) => {
            let mut checked = Vec::with_capacity(object.len());
            for (key, item) in object.iter() {
                checked.push((key.clone(), to_json(item)?));
            }
            Ok(JsonValue::object(checked))
        }
    }
}

/// `value`'s entries when it is an object.
///
/// `dpi_schema::Value` keeps its accessors narrow (`get`, `items`, `as_str`), so this is the one shape
/// test the contract layer needs.
pub fn as_object(value: &JsonValue) -> Option<&std::rc::Rc<JsonObject>> {
    match value {
        JsonValue::Object(object) => Some(object),
        _ => None,
    }
}

/// Whether `value` is strict JSON, as [`to_json`] accepts it.
pub fn is_json_value(value: &JsonValue) -> bool {
    to_json(value).is_ok()
}

/// `value` as strict JSON: the value itself, or why it is not one.
///
/// The original's name for the check that a value may be handed over as JSON; a Rust value is already
/// owned, so no copy happens.
pub fn copy_json(value: &JsonValue) -> Result<JsonValue, NotJson> {
    to_json(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn accepts_every_json_kind() {
        let value = JsonValue::object([
            ("a", JsonValue::Null),
            ("b", JsonValue::Bool(true)),
            ("c", JsonValue::number(1.5)),
            ("d", JsonValue::string("x")),
            (
                "e",
                JsonValue::array([JsonValue::number(0.0), JsonValue::string("y")]),
            ),
        ]);
        assert!(to_json(&value).is_ok());
        assert!(is_json_value(&value));
    }

    #[test]
    fn refuses_what_json_cannot_hold() {
        assert_eq!(to_json(&JsonValue::Undefined), Err(NotJson::Undefined));
        assert_eq!(
            to_json(&JsonValue::Number(f64::NAN)),
            Err(NotJson::NonFinite)
        );
        assert_eq!(
            to_json(&JsonValue::Number(f64::INFINITY)),
            Err(NotJson::NonFinite)
        );
        assert_eq!(
            to_json(&JsonValue::Bytes(Rc::new(vec![1, 2]))),
            Err(NotJson::Bytes)
        );
    }

    #[test]
    fn refuses_a_nested_violation() {
        let nested = JsonValue::array([JsonValue::number(1.0), JsonValue::Undefined]);
        assert_eq!(to_json(&nested), Err(NotJson::Undefined));
        assert!(!is_json_value(&nested));
    }

    #[test]
    fn keeps_a_checked_tree_unchanged() {
        let value = JsonValue::object([("a", JsonValue::array([JsonValue::Bool(false)]))]);
        assert_eq!(to_json(&value).unwrap().clone(), value);
        assert_eq!(
            dpi_schema::json::stringify(&to_json(&value).unwrap()),
            r#"{"a":[false]}"#
        );
    }
}
