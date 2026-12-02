// `compile()` and `Validator`: checks, errors, values, options and schemas from other sources.
//
// The original's `validator.test.ts` ported case by case. Its TypeBox-specific cases are kept where the
// behaviour is JSON Schema (`Type.Object`, `Type.BigInt` and `Type.Undefined` emit ordinary keywords) and
// dropped where they test TypeBox's own API.
//
// Every JSON literal here uses `json!`-style helpers rather than a raw string, so a `$ref` value cannot be
// mistaken for a string delimiter.

use std::rc::Rc;

use dpi_schema::bigint::BigInt;
use dpi_schema::{
    CompileOptions, Draft, Formats, JsonSchema, ParseResult, UnresolvedRefs, ValidationError,
    Value, compile, json,
};

/// Parses JSON text, failing the test with its text when it does not parse.
fn parse(text: &str) -> Value {
    json::parse(text).unwrap_or_else(|error| panic!("{text}: {error}"))
}

fn schema(text: &str) -> JsonSchema {
    JsonSchema::from(parse(text))
}

fn error(path: &str, keyword: &str, message: &str) -> ValidationError {
    ValidationError {
        path: path.to_string(),
        keyword: keyword.to_string(),
        message: message.to_string(),
    }
}

fn compile_with(schema: JsonSchema, options: &CompileOptions) -> dpi_schema::Validator {
    compile(schema, options).expect("compiles")
}

fn check_schema(schema: JsonSchema) -> dpi_schema::Validator {
    compile_with(schema, &CompileOptions::new())
}

/// The `read` schema of the original's tests.
const READ: &str = concat!(
    r##"{"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"integer","minimum":1}},"##,
    r##""required":["path"],"additionalProperties":false}"##
);

/// The tagged-union block schema of the original's tests, as an array item.
const BLOCKS: &str = concat!(
    r##"{"type":"array","items":{"anyOf":["##,
    r##"{"type":"object","properties":{"kind":{"const":"text"},"text":{"type":"string"}},"##,
    r##""required":["kind","text"],"additionalProperties":false},"##,
    r##"{"type":"object","properties":{"kind":{"const":"image"},"width":{"type":"integer","minimum":0}},"##,
    r##""required":["kind","width"],"additionalProperties":false}]}}"##
);

fn block() -> JsonSchema {
    schema(BLOCKS)
}

#[test]
fn reports_a_missing_field_and_an_unknown_field_at_the_field() {
    let validator = check_schema(schema(READ));
    assert_eq!(
        validator.errors(&parse(r##"{"offset":0,"extra":true}"##)),
        vec![
            error("/path", "required", "missing"),
            error("/offset", "minimum", "expected >= 1"),
            error("/extra", "additionalProperties", "unknown field"),
        ]
    );
    assert!(validator.errors(&parse(r##"{"path":"a.ts"}"##)).is_empty());
}

#[test]
fn reports_the_branch_a_tagged_union_selects() {
    let validator = check_schema(block());
    assert_eq!(
        validator.errors(&parse(
            r##"[{"kind":"text","text":"a"},{"kind":"image","width":-1}]"##
        )),
        vec![error("/1/width", "minimum", "expected >= 0")]
    );
    assert_eq!(
        validator.errors(&parse(r##"[{"kind":"video"}]"##)),
        vec![error(
            "/0/kind",
            "anyOf",
            "expected one of [\"text\",\"image\"]"
        )]
    );
}

#[test]
fn escapes_tilde_and_slash_in_paths_as_a_json_pointer_does() {
    let validator = check_schema(schema(
        r##"{"type":"object","properties":{"a/b~c":{"type":"string"}}}"##,
    ));
    assert_eq!(
        validator.errors(&parse(r##"{"a/b~c":1}"##)),
        vec![error("/a~1b~0c", "type", "expected string, got integer")]
    );
}

#[test]
fn follows_a_ref_into_the_referenced_schema() {
    let validator = check_schema(schema(concat!(
        r##"{"$defs":{"point":{"type":"object","properties":{"x":{"type":"number"}},"##,
        r##""required":["x"]}},"type":"array","items":{"$ref":"#/$defs/point"}}"##
    )));
    assert_eq!(
        validator.errors(&parse(r##"[{"x":1},{}]"##)),
        vec![error("/1/x", "required", "missing")]
    );
}

#[test]
fn treats_a_property_set_to_undefined_as_absent() {
    let validator = check_schema(schema(READ));
    let present = Value::object([
        ("path", Value::string("a.ts")),
        ("offset", Value::Undefined),
    ]);
    assert!(validator.check(&present));
    // A required property set to `undefined` is present but its schema does not accept it, so it is
    // reported as missing.
    assert!(!validator.check(&Value::object([("path", Value::Undefined)])));
}

#[test]
fn checks_bytes_as_a_byte_string_with_length_bounds() {
    let validator = check_schema(schema(
        r##"{"type":"object","properties":{"data":{"type":"bytes","maxLength":4}}}"##,
    ));
    let four = Value::Bytes(Rc::new(vec![0; 4]));
    let five = Value::Bytes(Rc::new(vec![0; 5]));
    assert!(validator.check(&Value::object([("data", four)])));
    assert!(!validator.check(&Value::object([("data", five.clone())])));
    assert!(!validator.check(&Value::object([(
        "data",
        Value::array([Value::Number(1.0)])
    )])));
    assert_eq!(
        validator.errors(&Value::object([("data", five)])),
        vec![error("/data", "maxLength", "expected at most 4 bytes")]
    );
    // Bytes are not an object.
    assert!(!check_schema(schema(r##"{"type":"object"}"##)).check(&Value::Bytes(Rc::new(vec![0]))));
}

#[test]
fn checks_properties_named_like_object_prototype_members_as_own_properties() {
    let validator = check_schema(schema(concat!(
        r##"{"type":"object","properties":{"constructor":{"type":"string"},"##,
        r##""toString":{"type":"number"}},"required":["constructor"],"additionalProperties":false}"##
    )));
    assert!(!validator.check(&parse("{}")));
    assert!(validator.check(&parse(r##"{"constructor":"a"}"##)));
    assert!(!validator.check(&parse(r##"{"constructor":"a","toString":"b"}"##)));
    // A type named like a prototype member matches nothing.
    assert!(!check_schema(schema(r##"{"type":"constructor"}"##)).check(&Value::Number(1.0)));
}

#[test]
fn rejects_nan_and_infinity_as_a_number_or_an_integer() {
    for text in [
        r##"{"type":"number"}"##,
        r##"{"type":"integer"}"##,
        r##"{"type":"number","minimum":0}"##,
        r##"{"type":["number","string"]}"##,
        r##"{"anyOf":[{"type":"number"},{"type":"null"}]}"##,
    ] {
        let validator = check_schema(schema(text));
        for number in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(!validator.check(&Value::Number(number)), "{text}: {number}");
        }
    }
    assert_eq!(
        check_schema(schema(r##"{"type":"number"}"##)).errors(&Value::Number(f64::NAN)),
        vec![error("", "type", "expected number, got NaN")]
    );
}

#[test]
fn treats_format_as_an_annotation_unless_formats_are_given() {
    let schema = schema(r##"{"type":"string","format":"email"}"##);
    assert!(check_schema(schema.clone()).check(&Value::string("not an email")));
    let options = CompileOptions::new().formats(Rc::new(Formats::all().clone()));
    let with_formats = compile_with(schema, &options);
    assert!(!with_formats.check(&Value::string("not an email")));
    assert!(with_formats.check(&Value::string("a@example.com")));
}

#[test]
fn resolves_a_ref_to_a_registered_document() {
    let point =
        schema(r##"{"type":"object","properties":{"x":{"type":"number"}},"required":["x"]}"##);
    let options = CompileOptions::new().schema("https://example.com/point.json", point);
    let validator = compile_with(
        schema(r##"{"$ref":"https://example.com/point.json"}"##),
        &options,
    );
    assert!(validator.check(&parse(r##"{"x":1}"##)));
    assert!(!validator.check(&parse("{}")));
}

#[test]
fn fails_for_a_ref_that_names_nothing() {
    for text in [
        r##"{"$ref":"https://example.com/missing.json"}"##,
        r##"{"$ref":"#/$defs/missing"}"##,
    ] {
        let error = compile(schema(text), &CompileOptions::new())
            .err()
            .expect("must fail");
        assert!(
            error.to_string().contains("Unresolved $ref"),
            "unexpected error: {error}"
        );
    }
}

#[test]
fn applies_draft_7_semantics_where_a_ref_overrides_its_siblings() {
    let text = concat!(
        r##"{"definitions":{"s":{"type":"string"}},"$ref":"#/definitions/s","##,
        r##""maxLength":1}"##
    );
    let seven = CompileOptions::new().draft(Draft::Seven);
    assert!(compile_with(schema(text), &seven).check(&Value::string("ab")));
    assert!(!check_schema(schema(text)).check(&Value::string("ab")));
}

#[test]
fn compiles_a_recursive_schema() {
    let text = concat!(
        r##"{"type":"object","properties":{"value":{"type":"number"},"##,
        r##""children":{"type":"array","items":{"$ref":"#"}}},"required":["value"]}"##
    );
    let validator = check_schema(schema(text));
    assert!(validator.check(&parse(
        r##"{"value":1,"children":[{"value":2,"children":[{"value":3}]}]}"##
    )));
    assert_eq!(
        validator.errors(&parse(
            r##"{"value":1,"children":[{"value":2,"children":[{}]}]}"##
        )),
        vec![error("/children/0/children/0/value", "required", "missing")]
    );
}

#[test]
fn applies_a_relative_root_id_once_when_resolving_local_references() {
    // The original's issue #11697: a relative root `$id` must not be applied twice.
    let text = concat!(
        r##"{"$id":"schemas/tool.json","type":"object","##,
        r##""properties":{"count":{"$ref":"#/$defs/count"}},"required":["count"],"##,
        r##""$defs":{"count":{"type":"integer"}}}"##
    );
    assert!(check_schema(schema(text)).check(&parse(r##"{"count":2}"##)));
    let options = CompileOptions::new().unresolved_refs(UnresolvedRefs::Reject);
    let checked = compile_with(schema(text), &options);
    assert!(checked.check(&parse(r##"{"count":2}"##)));
    assert_eq!(
        checked.errors(&parse(r##"{"count":"a"}"##)),
        vec![error("/count", "type", "expected integer, got string")]
    );
    let coercing = CompileOptions::new().coerce(true);
    assert!(matches!(
        compile_with(schema(text), &coercing).parse(&parse(r##"{"count":"2"}"##)),
        ParseResult::Ok(_)
    ));
}

#[test]
fn applies_a_relative_root_id_once_in_schemas_with_unevaluated_keywords() {
    let properties = concat!(
        r##"{"$id":"schemas/tool.json","type":"object","##,
        r##""properties":{"count":{"$ref":"#/$defs/count"}},"$defs":{"count":{"type":"integer"}},"##,
        r##""unevaluatedProperties":false}"##
    );
    let options = CompileOptions::new().unresolved_refs(UnresolvedRefs::Reject);
    let checked = compile_with(schema(properties), &options);
    assert!(checked.check(&parse(r##"{"count":2}"##)));
    assert_eq!(
        checked.errors(&parse(r##"{"count":2,"extra":1}"##)),
        vec![error("/extra", "unevaluatedProperties", "unknown field")]
    );
    let items = concat!(
        r##"{"$id":"schemas/list.json","type":"array","##,
        r##""prefixItems":[{"$ref":"#/$defs/count"}],"$defs":{"count":{"type":"integer"}},"##,
        r##""unevaluatedItems":false}"##
    );
    assert!(compile_with(schema(items), &options).check(&parse("[2]")));
    assert!(!check_schema(schema(items)).check(&parse("[2,3]")));
}

#[test]
fn explains_errors_under_nested_resources_with_a_relative_id() {
    let cloned = concat!(
        r##"{"$id":"https://example.com/root.json","allOf":[{"$ref":"#/$defs/child"}],"##,
        r##""$defs":{"child":{"$id":"schemas/tool.json","$ref":"#/$defs/props","##,
        r##""unevaluatedProperties":false,"$defs":{"props":{"properties":{"count":{"type":"integer"}}}}}}}"##
    );
    assert_eq!(
        check_schema(schema(cloned)).errors(&parse(r##"{"count":2,"extra":1}"##)),
        vec![error("/extra", "unevaluatedProperties", "unknown field")]
    );
    let branch = concat!(
        r##"{"$id":"https://example.com/root.json","anyOf":[{"$id":"a/b.json","##,
        r##""$ref":"#/$defs/n","$defs":{"n":{"type":"integer"}}},{"type":"boolean"}]}"##
    );
    assert_eq!(
        check_schema(schema(branch)).errors(&parse("{}")),
        vec![error("", "type", "expected integer, got object")]
    );
}

#[test]
fn fails_for_a_malformed_schema() {
    let error = compile(
        schema(r##"{"properties":{"a":1}}"##),
        &CompileOptions::new(),
    )
    .err()
    .expect("must fail");
    assert!(
        error.to_string().contains("must be an object or a boolean"),
        "unexpected error: {error}"
    );
}

#[test]
fn rejects_only_values_at_their_place_with_unresolved_refs_reject() {
    for text in [
        "{\"type\":\"object\",\"properties\":{\"t\":{\"$ref\":\"#/definitions/Missing\"}}}",
        "{\"type\":\"object\",\"properties\":{\"t\":{\"$ref\":\"https://example.com/schemas/t.json\"}}}",
    ] {
        let options = CompileOptions::new().unresolved_refs(UnresolvedRefs::Reject);
        let checked = compile_with(schema(text), &options);
        assert!(checked.check(&parse("{}")));
        assert!(!checked.check(&parse(r##"{"t":1}"##)));
    }
    let dangling =
        schema("{\"type\":\"object\",\"properties\":{\"t\":{\"$ref\":\"#/definitions/Missing\"}}}");
    let options = CompileOptions::new().unresolved_refs(UnresolvedRefs::Reject);
    assert_eq!(
        compile_with(dangling, &options).errors(&parse(r##"{"t":1}"##)),
        vec![error(
            "/t",
            "$ref",
            "unresolved reference #/definitions/Missing"
        )]
    );
}

#[test]
fn leaves_values_at_an_unresolved_ref_uncoerced() {
    let dangling =
        schema("{\"type\":\"object\",\"properties\":{\"t\":{\"$ref\":\"#/definitions/Missing\"}}}");
    let options = CompileOptions::new()
        .unresolved_refs(UnresolvedRefs::Reject)
        .coerce(true);
    match compile_with(dangling, &options).parse(&parse(r##"{"t":"1"}"##)) {
        ParseResult::Err(errors) => assert_eq!(
            errors,
            vec![error(
                "/t",
                "$ref",
                "unresolved reference #/definitions/Missing"
            )]
        ),
        ParseResult::Ok(_) => panic!("the unresolved reference must reject"),
    }
}

#[test]
fn counts_code_points_not_utf16_units() {
    // A Rust string cannot hold an unpaired surrogate, so the original's unpaired-surrogate cases are
    // unreachable here; a pair is one code point and a combining sequence is two.
    assert!(
        check_schema(schema(r##"{"type":"string","maxLength":1}"##)).check(&Value::string("😀"))
    );
    assert!(
        !check_schema(schema(r##"{"type":"string","minLength":2}"##)).check(&Value::string("😀"))
    );
    assert!(
        check_schema(schema(r##"{"type":"string","minLength":2}"##)).check(&Value::string("😀a"))
    );
}

#[test]
fn lists_at_most_twenty_enum_values() {
    let values: Vec<Value> = (0..5000)
        .map(|index| Value::string(format!("v{index}")))
        .collect();
    let object = Value::object([
        ("type", Value::string("object")),
        (
            "properties",
            Value::object([(
                "e",
                Value::object([
                    ("type", Value::string("string")),
                    ("enum", Value::array(values.clone())),
                ]),
            )]),
        ),
    ]);
    let validator = check_schema(JsonSchema::from(object));
    assert!(validator.check(&parse(r##"{"e":"v4999"}"##)));
    let listed = json::stringify(&Value::array(values[..20].to_vec()));
    let expected = format!(
        "expected one of {}, ... and 4980 more]",
        &listed[..listed.len() - 1]
    );
    assert_eq!(
        validator.errors(&parse(r##"{"e":"v5000"}"##))[0].message,
        expected
    );
    assert_eq!(
        check_schema(schema(r##"{"enum":["a","b"]}"##)).errors(&Value::string("c")),
        vec![error("", "enum", "expected one of [\"a\",\"b\"]")]
    );
}

#[test]
fn describes_contains_bounds_in_words() {
    let message = |text: &str| {
        check_schema(schema(&format!(r##"{{"type":"array",{text}}}"##)))
            .errors(&parse(r##"["a"]"##))
            .first()
            .map(|error| error.message.clone())
            .unwrap_or_default()
    };
    assert_eq!(
        message(r##""contains":{"type":"number"}"##),
        "expected at least 1 matching item"
    );
    assert_eq!(
        message(r##""contains":{"type":"number"},"minContains":2"##),
        "expected at least 2 matching items"
    );
    assert_eq!(
        message(r##""contains":{"type":"string"},"maxContains":0,"minContains":0"##),
        "expected at most 0 matching items"
    );
    assert_eq!(
        message(r##""contains":{"type":"number"},"minContains":1,"maxContains":3"##),
        "expected between 1 and 3 matching items"
    );
}

#[test]
fn blames_a_one_of_failure_on_the_branch_that_declares_most_properties() {
    let filter = concat!(
        r##"{"type":"object","properties":{"where":{"$ref":"#/$defs/F"}},"##,
        r##""$defs":{"F":{"oneOf":["##,
        r##"{"type":"object","properties":{"field":{"type":"string"},"eq":{"type":"string"}},"##,
        r##""required":["field","eq"],"additionalProperties":false},"##,
        r##"{"type":"object","properties":{"and":{"type":"array","items":{"$ref":"#/$defs/F"}}},"##,
        r##""required":["and"],"additionalProperties":false}]}}}"##
    );
    assert_eq!(
        check_schema(schema(filter)).errors(&parse(
            r##"{"where":{"and":[{"field":"a","eq":1,"x":2}]}}"##
        )),
        vec![
            error("/where/and/0/eq", "type", "expected string, got integer"),
            error("/where/and/0/x", "additionalProperties", "unknown field"),
        ]
    );
}

#[test]
fn explains_one_object_reached_through_the_same_reference_at_two_paths() {
    let text = concat!(
        r##"{"type":"object","properties":{"a":{"$ref":"#/$defs/P"},"b":{"$ref":"#/$defs/P"}},"##,
        r##""$defs":{"P":{"type":"object","properties":{"n":{"type":"integer"}}}}}"##
    );
    assert_eq!(
        check_schema(schema(text)).errors(&parse(r##"{"a":{"n":"x"},"b":{"n":"x"}}"##)),
        vec![
            error("/a/n", "type", "expected integer, got string"),
            error("/b/n", "type", "expected integer, got string"),
        ]
    );
}

#[test]
fn checks_url_and_json_pointer_uri_fragment() {
    let options = CompileOptions::new().formats(Rc::new(Formats::all().clone()));
    let url = compile_with(schema(r##"{"type":"string","format":"url"}"##), &options);
    assert!(url.check(&Value::string("https://example.com/a?b=1")));
    assert!(!url.check(&Value::string("not a url")));
    let fragment = compile_with(
        schema(r##"{"type":"string","format":"json-pointer-uri-fragment"}"##),
        &options,
    );
    assert!(fragment.check(&Value::string("#/a/b~1c")));
    assert!(!fragment.check(&Value::string("#/a b")));
    assert!(!fragment.check(&Value::string("/a")));
}

#[test]
fn checks_a_bigint_with_its_bounds() {
    let union = schema(r##"{"anyOf":[{"type":"bigint","minimum":0},{"type":"null"}]}"##);
    let validator = check_schema(union);
    for value in [
        Value::BigInt(Rc::new(BigInt::parse("5").expect("5"))),
        Value::BigInt(Rc::new(BigInt::zero())),
        Value::Null,
    ] {
        assert!(validator.check(&value));
    }
    for value in [
        Value::BigInt(Rc::new(BigInt::parse("-1").expect("-1"))),
        Value::Number(5.0),
        Value::string("5"),
        Value::Undefined,
    ] {
        assert!(!validator.check(&value));
    }
    let bounded = check_schema(schema(r##"{"type":"bigint","maximum":10,"multipleOf":5}"##));
    assert!(bounded.check(&Value::BigInt(Rc::new(BigInt::parse("10").expect("10")))));
    assert!(!bounded.check(&Value::BigInt(Rc::new(BigInt::parse("7").expect("7")))));
    assert_eq!(
        check_schema(schema(r##"{"type":"bigint","minimum":0}"##))
            .errors(&Value::BigInt(Rc::new(BigInt::parse("-2").expect("-2")))),
        vec![error("", "minimum", "expected >= 0")]
    );
    assert_eq!(
        check_schema(schema(r##"{"type":"bigint"}"##)).errors(&Value::Number(2.0)),
        vec![error("", "type", "expected bigint, got integer")]
    );
}

#[test]
fn a_required_property_set_to_undefined_must_be_present_and_accepted() {
    assert!(check_schema(schema(r##"{"type":"undefined"}"##)).check(&Value::Undefined));
    assert!(!check_schema(schema(r##"{"type":"undefined"}"##)).check(&Value::Null));
    let text = concat!(
        r##"{"type":"object","properties":{"selection":{"const":"average"},"##,
        r##""principalId":{"type":"undefined"}},"required":["selection","principalId"],"##,
        r##""additionalProperties":false}"##
    );
    let validator = check_schema(schema(text));
    let present = Value::object([
        ("selection", Value::string("average")),
        ("principalId", Value::Undefined),
    ]);
    assert!(validator.check(&present));
    assert!(!validator.check(&parse(r##"{"selection":"average"}"##)));
    assert!(!validator.check(&parse(r##"{"selection":"average","principalId":"x"}"##)));
    assert!(!validator.check(&parse(r##"{"selection":"average","principalId":null}"##)));
    assert_eq!(
        validator.errors(&parse(r##"{"selection":"average"}"##)),
        vec![error("/principalId", "required", "missing")]
    );
    assert_eq!(
        validator.errors(&parse(r##"{"selection":"average","principalId":"x"}"##)),
        vec![error(
            "/principalId",
            "type",
            "expected undefined, got string"
        )]
    );
}

#[test]
fn checks_multiple_of_bigints_exactly() {
    let five = check_schema(schema(r##"{"type":"bigint","multipleOf":5}"##));
    let huge = BigInt::parse(&format!("1{}", "0".repeat(400))).expect("a 401-digit integer");
    assert!(five.check(&Value::BigInt(Rc::new(huge))));
    let plus_one = BigInt::parse(&format!("1{}1", "0".repeat(399))).expect("a 401-digit integer");
    assert!(!five.check(&Value::BigInt(Rc::new(plus_one))));
    // A bigint is no multiple of 0 or of a fraction.
    assert!(
        !check_schema(schema(r##"{"multipleOf":0}"##))
            .check(&Value::BigInt(Rc::new(BigInt::parse("4").expect("4"))))
    );
    assert!(
        !check_schema(schema(r##"{"multipleOf":0.5}"##))
            .check(&Value::BigInt(Rc::new(BigInt::parse("3").expect("3"))))
    );
}

#[test]
fn a_detached_check_function_works_without_its_validator() {
    let check = check_schema(schema(READ)).check_fn();
    let values = [parse(r##"{"path":"a"}"##), parse(r##"{"path":1}"##)];
    let passing: Vec<&Value> = values.iter().filter(|value| check(value)).collect();
    assert_eq!(passing.len(), 1);
    assert_eq!(passing[0], &values[0]);
}

#[test]
fn a_validator_never_modifies_its_schema() {
    // The original deep-freezes a schema and asserts its JSON is unchanged; a `Value` is immutable, so the
    // equivalent is that the text the validator was given still reads the same.
    let schema = block();
    let before = json::stringify(&schema.as_value());
    let validator = check_schema(schema.clone());
    assert!(validator.check(&parse(r##"[{"kind":"text","text":"x"}]"##)));
    assert_eq!(
        validator
            .errors(&parse(r##"[{"kind":"image","width":-1}]"##))
            .len(),
        1
    );
    assert_eq!(json::stringify(&schema.as_value()), before);
}

#[test]
fn a_frozen_schema_compiles_and_coerces() {
    // There is no `freeze` in Rust; the guarantee is that a schema is immutable once read, which a
    // `coerce` that wrote into it would break. The value's object identity is the evidence: coercion must
    // copy the value, never the schema.
    let text = r##"{"type":"object","properties":{"n":{"type":"integer"}}}"##;
    let options = CompileOptions::new().coerce(true);
    let validator = compile_with(schema(text), &options);
    assert_eq!(
        validator.coerce(&parse(r##"{"n":"7"}"##)),
        parse(r##"{"n":7}"##)
    );
    // The same validator still coerces the same way, which a schema mutated by the first call could not.
    assert_eq!(
        validator.coerce(&parse(r##"{"n":"7"}"##)),
        parse(r##"{"n":7}"##)
    );
}
