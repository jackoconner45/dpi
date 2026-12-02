// JSON equality, as `const`, `enum` and `uniqueItems` compare it (the original's `deepEqual`, exported as
// `equal`, a drop-in for TypeBox's `Value.Equal`).
//
// The cases are the original's `equal.test.ts`, with the expectations taken from TypeBox's `Value.Equal`
// (which that test compares against) rather than from a reading of `deepEqual`.

use dpi_schema::{Value, equal, json};

fn value(text: &str) -> Value {
    json::parse(text).unwrap_or_else(|error| panic!("{text}: {error}"))
}

#[test]
fn equality_is_structural_and_order_insensitive_for_objects() {
    let cases: &[(&str, &str, bool)] = &[
        ("1", "1", true),
        ("\"a\"", "\"b\"", false),
        ("null", "null", true),
        // `[null, undefined]` is false in TypeBox's `Value.Equal`, and both sides are distinct values here.
        ("null", "false", false),
        (
            r#"{"a":1,"b":[1,{"c":2}]}"#,
            r#"{"b":[1,{"c":2}],"a":1}"#,
            true,
        ),
        (r#"{"a":1}"#, r#"{"a":1,"b":2}"#, false),
        ("[1,2]", "[2,1]", false),
        ("[1]", r#"{"0":1}"#, false),
        ("{}", "[]", false),
    ];
    for (a, b, expected) in cases {
        assert_eq!(equal(&value(a), &value(b)), *expected, "{a} == {b}?");
        assert_eq!(equal(&value(b), &value(a)), *expected, "{b} == {a}?");
    }
}

#[test]
fn numbers_compare_like_javascript_strict_equality() {
    // `===` says `-0 === 0` and `NaN !== NaN`, and `deepEqual` starts with `a === b`.
    assert!(equal(&Value::Number(-0.0), &Value::Number(0.0)));
    assert!(!equal(&Value::Number(f64::NAN), &Value::Number(f64::NAN)));
    assert!(!equal(&Value::Number(1.0), &Value::string("1")));
    // A bigint and a number are never equal, as `2n === 2` is false.
    assert!(!equal(
        &json::bigint_value(dpi_schema::bigint::BigInt::parse("2").expect("2")),
        &Value::Number(2.0)
    ));
}

#[test]
fn undefined_values_are_equal_and_differ_from_null() {
    assert!(equal(&Value::Undefined, &Value::Undefined));
    assert!(!equal(&Value::Undefined, &Value::Null));
    // `{"a": undefined}` has one key and `{}` has none, so TypeBox's `Value.Equal` says they differ.
    let with_undefined = Value::object([("a", Value::Undefined)]);
    assert!(!equal(
        &with_undefined,
        &Value::object(Vec::<(String, Value)>::new())
    ));
}
