// Plain JSON compared without text: whether a value read from plugin code is equal to one read before.
//
// `AGENTS.md`: "Never compare values by serializing them". The hot path of an admission re-read and of
// a wake compares two values field by field, and the original's `sameJson` exists for exactly that
// (design §11, §30).
//
// It compares as their canonical JSON texts would: object keys in any order, `-0` as `0`, and a field
// that is missing other than one that is `undefined`. Everything a canonical text cannot tell apart is
// equal here, and nothing else is.

use dpi_schema::Value as JsonValue;

/// Whether `value` is the plain JSON `kept` is (a value read before).
///
/// Object keys in any order and `-0` as `0`; a field that is missing is not a field that is `undefined`, as
/// `Object.hasOwn` decides. `skip` names a key of the outer objects left out of both. Allocates nothing and
/// counts nothing: its caller counts the walk.
pub fn same_json(kept: &JsonValue, value: &JsonValue, skip: Option<&str>) -> bool {
    match (kept, value) {
        (JsonValue::Number(left), JsonValue::Number(right)) => {
            left == right || (left.is_nan() && right.is_nan())
        }
        (JsonValue::Array(left), JsonValue::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right.iter())
                    .all(|(left, right)| same_json(left, right, None))
        }
        (JsonValue::Object(left), JsonValue::Object(right)) => {
            let mut keys = 0;
            for (key, right_value) in right.iter() {
                if Some(&**key) == skip {
                    continue;
                }
                let Some(left_value) = left.get(key) else {
                    // A field only the right side has is a difference, whether its value is `undefined` or
                    // not: the original's `Object.hasOwn`.
                    return false;
                };
                if !same_json(left_value, right_value, None) {
                    return false;
                }
                keys += 1;
            }
            for (key, _) in left.iter() {
                if Some(&**key) != skip {
                    keys -= 1;
                }
            }
            keys == 0
        }
        // Bytes, bigints and `undefined` are compared by identity in the original (bytes) or as values
        // (the rest); a `Value` derives `PartialEq` for exactly those cases.
        (left, right) => left == right,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_json_in_any_key_order_is_equal() {
        let left =
            JsonValue::object([("a", JsonValue::number(1.0)), ("b", JsonValue::string("x"))]);
        let right =
            JsonValue::object([("b", JsonValue::string("x")), ("a", JsonValue::number(1.0))]);
        assert!(same_json(&left, &right, None));
    }

    #[test]
    fn negative_zero_is_zero_and_a_missing_field_is_not_undefined() {
        assert!(same_json(
            &JsonValue::number(0.0),
            &JsonValue::number(-0.0),
            None
        ));
        let missing = JsonValue::object([("a", JsonValue::number(1.0))]);
        let undefined =
            JsonValue::object([("a", JsonValue::number(1.0)), ("b", JsonValue::Undefined)]);
        // The right side has a field the left side does not; the original's `Object.hasOwn` refuses it.
        assert!(!same_json(&missing, &undefined, None));
        assert!(same_json(&undefined, &undefined, None));
    }

    #[test]
    fn a_different_value_or_length_is_different() {
        assert!(!same_json(
            &JsonValue::number(1.0),
            &JsonValue::number(2.0),
            None
        ));
        assert!(!same_json(
            &JsonValue::array([JsonValue::number(1.0)]),
            &JsonValue::array([JsonValue::number(1.0), JsonValue::number(2.0)]),
            None
        ));
        assert!(!same_json(
            &JsonValue::object([("a", JsonValue::number(1.0))]),
            &JsonValue::object([("a", JsonValue::number(1.0)), ("b", JsonValue::Bool(false))]),
            None
        ));
    }

    #[test]
    fn a_skipped_key_is_left_out_of_both_sides() {
        let left = JsonValue::object([
            ("a", JsonValue::number(1.0)),
            ("skip", JsonValue::string("x")),
        ]);
        let right = JsonValue::object([("a", JsonValue::number(1.0))]);
        assert!(same_json(&left, &right, Some("skip")));
        assert!(!same_json(&left, &right, None));
    }
}
