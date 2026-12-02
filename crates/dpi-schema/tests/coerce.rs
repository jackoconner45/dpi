// The coercion oracle: the three passes over a generated matrix of schema/value pairs.
//
// `tests/fixtures/coerce.json` is produced by `tools/gen-schema-coerce.mjs`, which runs the original's
// coercer (pass 2) and its compiled `coerce()` (all three passes) over the matrix. Coercion is the part of
// the package most likely to drift, so its expectations come from the original, not from a reading of it.

use std::rc::Rc;

use dpi_schema::{CoercingValidator, CompileOptions, Formats, JsonSchema, Value, compile, json};

/// Rebuilds a value the fixture encoded: bigint, undefined and non-finite numbers are tagged.
fn decode(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            if let Some(Value::String(text)) = object.get("$bigint") {
                return json::bigint_value(
                    dpi_schema::bigint::BigInt::parse(text).expect("a tagged bigint parses"),
                );
            }
            if object.get("$undefined") == Some(&Value::Bool(true)) {
                return Value::Undefined;
            }
            if let Some(Value::String(text)) = object.get("$number") {
                return Value::Number(match &**text {
                    "NaN" => f64::NAN,
                    "Infinity" => f64::INFINITY,
                    "-Infinity" => f64::NEG_INFINITY,
                    other => other.parse().expect("a tagged number parses"),
                });
            }
            Value::object(
                object
                    .iter()
                    .map(|(key, value)| (Rc::clone(key), decode(value))),
            )
        }
        Value::Array(items) => Value::array(items.iter().map(decode)),
        other => other.clone(),
    }
}

/// The observable shape of a coercion result: JSON equality, which is what the fixture compares.
fn same(expected: &Value, actual: &Value) -> bool {
    // `-0`, `NaN` and `undefined` have no JSON form; the fixture tags them and `decode` rebuilt them, so a
    // structural comparison is what is left.
    match (expected, actual) {
        (Value::Number(a), Value::Number(b)) => {
            (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits()
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| same(value, other)))
        }
        _ => expected == actual,
    }
}

fn compile_coercing(schema: &Value) -> CoercingValidator {
    let options = CompileOptions::new()
        .coerce(true)
        .formats(Rc::new(Formats::all().clone()));
    let validator =
        compile(JsonSchema::from(schema.clone()), &options).expect("the schema compiles");
    CoercingValidator::from_validator(validator)
}

#[test]
fn coercion_matches_the_original() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coerce.json");
    let fixture =
        json::parse(&std::fs::read_to_string(&path).expect("the coercion fixture exists"))
            .expect("the fixture is JSON");
    let cases = fixture
        .get("cases")
        .and_then(Value::as_array)
        .expect("the fixture has cases");
    let mut mismatches = Vec::new();
    let mut checked = 0usize;
    for case in cases {
        let label = case
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let Some(error) = case.get("error") else {
            continue;
        };
        if error != &Value::Null {
            // The original throws on this case; the port must fail the same way or not at all, and the
            // fixture records only that it threw.
            continue;
        }
        let schema = case.get("schema").expect("a case has a schema");
        let value = decode(case.get("value").expect("a case has a value"));
        let expected = decode(case.get("expected").expect("a case has an expected value"));
        let validator = compile_coercing(schema);
        let actual = if label.ends_with("(pass 2 only)") {
            validator.convert_only(&value)
        } else {
            validator.coerce(&value)
        };
        checked += 1;
        if !same(&expected, &actual) {
            mismatches.push(format!(
                "{label}\n  expected {}\n  actual   {}",
                json::stringify(&expected),
                json::stringify(&actual)
            ));
        }
    }
    if !mismatches.is_empty() {
        panic!(
            "{} of {checked} coercion cases differ:\n{}",
            mismatches.len(),
            mismatches
                .iter()
                .take(25)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    assert!(checked > 500, "the fixture's case count changed: {checked}");
    println!("{checked} coercion cases match the original");
}
