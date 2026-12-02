// Schema helpers: Chord's short constructors over dpi-schema's builders, and the declarations of a
// method, a keyed member, an event member and a grantable member.
//
// The builders keep the shapes contracts were fingerprinted with: a literal carries its `type`, `oneOf`
// is a union of literals, `map` is a pattern-property record. A snapshot sorts a schema node's keys, so
// the order here does not reach the fingerprint; what does reach it is the *set* of keywords, which the
// snapshot refuses when it is outside Chord's vocabulary.
//
// A declaration is a value, not a Rust type: `str()` returns a [`Schema`], `method(args, result)` a
// [`Method`], and a contract is a struct of those. The original leans on generic inference to type a
// factory's arguments and members; a Rust caller writes its own types, so the declaration only has to
// produce the same JSON Schema.

use std::rc::Rc;

use dpi_schema::Value as JsonValue;

use crate::contracts::host_kind::HostKind;
use crate::contracts::message::MessageData;

/// Bounds of a string length, a number or an array length.
#[derive(Clone, Copy, Debug, Default)]
pub struct Bounds {
    /// The smallest allowed value.
    pub min: Option<f64>,
    /// The largest allowed value.
    pub max: Option<f64>,
}

impl Bounds {
    /// No bounds.
    pub const fn new() -> Bounds {
        Bounds {
            min: None,
            max: None,
        }
    }

    /// Sets the smallest allowed value.
    pub fn min(mut self, min: f64) -> Bounds {
        self.min = Some(min);
        self
    }

    /// Sets the largest allowed value.
    pub fn max(mut self, max: f64) -> Bounds {
        self.max = Some(max);
        self
    }
}

/// A declared schema: the JSON Schema value, and nothing else.
///
/// The original's builders also carry the static TypeScript type of the values they accept. Rust has no
/// such inference, so a declaration is the schema; what a caller stores in state is its own Rust type.
#[derive(Clone, Debug)]
pub struct Schema {
    value: JsonValue,
    /// Whether this is `opt(...)`, which only an object field can be.
    optional: bool,
}

impl Schema {
    /// A schema from a JSON Schema value: for a hand-written schema the builders cannot express.
    pub fn from_value(value: JsonValue) -> Schema {
        Schema {
            value,
            optional: false,
        }
    }

    /// The schema as JSON.
    pub fn value(&self) -> JsonValue {
        self.value.clone()
    }

    /// The schema as a borrowed JSON value.
    pub fn as_value(&self) -> &JsonValue {
        &self.value
    }

    /// Whether this is an optional object field.
    pub fn is_optional(&self) -> bool {
        self.optional
    }
}

/// An optional object field: `{ name: opt(str()) }` may omit `name`.
pub fn opt(schema: Schema) -> Schema {
    Schema {
        value: schema.value,
        optional: true,
    }
}

/// A string, with optional length bounds, pattern and default.
pub fn str() -> Schema {
    Schema::from_value(JsonValue::object([("type", JsonValue::string("string"))]))
}

/// A string within length bounds.
pub fn str_bounds(bounds: Bounds) -> Schema {
    let mut keywords: Vec<(Rc<str>, JsonValue)> =
        vec![(Rc::from("type"), JsonValue::string("string"))];
    push_bounds(&mut keywords, bounds, "minLength", "maxLength");
    Schema::from_value(JsonValue::object(keywords))
}

/// A string matching a pattern.
pub fn str_pattern(pattern: &str) -> Schema {
    Schema::from_value(JsonValue::object([
        (Rc::from("type"), JsonValue::string("string")),
        (Rc::from("pattern"), JsonValue::string(pattern)),
    ]))
}

/// A string with a declared default: a table column with one may be left out of a `put`.
pub fn str_default(value: &str) -> Schema {
    Schema::from_value(JsonValue::object([
        (Rc::from("type"), JsonValue::string("string")),
        (Rc::from("default"), JsonValue::string(value)),
    ]))
}

/// A finite number within optional bounds.
pub fn num() -> Schema {
    Schema::from_value(JsonValue::object([("type", JsonValue::string("number"))]))
}

/// A number within optional bounds.
pub fn num_bounds(bounds: Bounds) -> Schema {
    let mut keywords: Vec<(Rc<str>, JsonValue)> =
        vec![(Rc::from("type"), JsonValue::string("number"))];
    push_bounds(&mut keywords, bounds, "minimum", "maximum");
    Schema::from_value(JsonValue::object(keywords))
}

/// An integer within optional bounds.
pub fn int() -> Schema {
    Schema::from_value(JsonValue::object([("type", JsonValue::string("integer"))]))
}

/// An integer within optional bounds.
pub fn int_bounds(bounds: Bounds) -> Schema {
    let mut keywords: Vec<(Rc<str>, JsonValue)> =
        vec![(Rc::from("type"), JsonValue::string("integer"))];
    push_bounds(&mut keywords, bounds, "minimum", "maximum");
    Schema::from_value(JsonValue::object(keywords))
}

/// A boolean.
pub fn bool() -> Schema {
    Schema::from_value(JsonValue::object([("type", JsonValue::string("boolean"))]))
}

/// `null`; also the omitted side of a method.
pub fn nul() -> Schema {
    Schema::from_value(JsonValue::object([("type", JsonValue::string("null"))]))
}

/// Exactly the given value, with its JSON type: `{ type: "string", const: "a" }`.
///
/// The original's `lit`; named `lit_value` because `lit` is a Rust literal's own word and a re-export would
/// shadow nothing but reads oddly at a call site.
pub fn lit_value(value: JsonValue) -> Schema {
    let kind = match &value {
        JsonValue::String(_) => "string",
        JsonValue::Bool(_) => "boolean",
        JsonValue::Number(_) => "number",
        _ => "object",
    };
    Schema::from_value(JsonValue::object([
        (Rc::from("type"), JsonValue::string(kind)),
        (Rc::from("const"), value),
    ]))
}

/// One of the given string literals: a union of `lit_value(...)` schemas, in order.
pub fn one_of<I, S>(values: I) -> Schema
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let branches: Vec<JsonValue> = values
        .into_iter()
        .map(|value| lit_value(JsonValue::string(value.into())).value())
        .collect();
    Schema::from_value(JsonValue::object([("anyOf", JsonValue::array(branches))]))
}

/// Any of the given schemas.
pub fn union(schemas: Vec<Schema>) -> Schema {
    Schema::from_value(JsonValue::object([(
        "anyOf",
        JsonValue::array(
            schemas
                .into_iter()
                .map(|schema| schema.value())
                .collect::<Vec<_>>(),
        ),
    )]))
}

/// A closed object: unknown fields are refused, and an `opt(...)` field may be omitted.
pub fn obj<I, K>(properties: I) -> Schema
where
    I: IntoIterator<Item = (K, Schema)>,
    K: Into<String>,
{
    let mut fields: Vec<(Rc<str>, JsonValue)> = Vec::new();
    let mut required: Vec<JsonValue> = Vec::new();
    for (name, schema) in properties {
        let name: Rc<str> = Rc::from(name.into());
        if !schema.is_optional() {
            required.push(JsonValue::string(name.clone()));
        }
        fields.push((name, schema.value()));
    }
    let mut keywords: Vec<(Rc<str>, JsonValue)> = vec![
        (Rc::from("type"), JsonValue::string("object")),
        (Rc::from("properties"), JsonValue::object(fields)),
    ];
    if !required.is_empty() {
        keywords.push((Rc::from("required"), JsonValue::array(required)));
    }
    keywords.push((Rc::from("additionalProperties"), JsonValue::Bool(false)));
    Schema::from_value(JsonValue::object(keywords))
}

/// An array, with optional length bounds.
pub fn arr(items: Schema, bounds: Bounds) -> Schema {
    let mut keywords: Vec<(Rc<str>, JsonValue)> = vec![
        (Rc::from("type"), JsonValue::string("array")),
        (Rc::from("items"), items.value()),
    ];
    push_bounds(&mut keywords, bounds, "minItems", "maxItems");
    Schema::from_value(JsonValue::object(keywords))
}

/// A string-keyed record: one pattern property matching every key.
pub fn map(value: Schema) -> Schema {
    Schema::from_value(JsonValue::object([
        (Rc::from("type"), JsonValue::string("object")),
        (
            Rc::from("patternProperties"),
            JsonValue::object([(Rc::from("^.*$"), value.value())]),
        ),
    ]))
}

/// Any value.
pub fn unknown() -> Schema {
    Schema::from_value(JsonValue::object(Vec::<(Rc<str>, JsonValue)>::new()))
}

/// A `Uint8Array` leaf, checked by its type and length, never enumerated.
///
/// dpi-schema's extension of JSON Schema, for values that never pass through JSON: a method's argument
/// or result, never state.
pub fn bytes(bounds: Bounds) -> Schema {
    let mut keywords: Vec<(Rc<str>, JsonValue)> =
        vec![(Rc::from("type"), JsonValue::string("bytes"))];
    push_bounds(&mut keywords, bounds, "minLength", "maxLength");
    Schema::from_value(JsonValue::object(keywords))
}

/// Appends a bound keyword, leaving an absent bound out: a snapshot refuses `undefined`.
fn push_bounds(
    keywords: &mut Vec<(Rc<str>, JsonValue)>,
    bounds: Bounds,
    min_keyword: &'static str,
    max_keyword: &'static str,
) {
    if let Some(min) = bounds.min {
        keywords.push((Rc::from(min_keyword), JsonValue::number(min)));
    }
    if let Some(max) = bounds.max {
        keywords.push((Rc::from(max_keyword), JsonValue::number(max)));
    }
}

/// A method declaration: its argument and result schemas; an omitted side is `null` on the wire.
#[derive(Clone, Debug)]
pub struct Method {
    /// The arguments' schema.
    pub args: Schema,
    /// The result's schema.
    pub result: Schema,
}

/// A method with no arguments and no result.
pub fn method() -> Method {
    Method {
        args: nul(),
        result: nul(),
    }
}

/// A method with arguments and no result.
pub fn method_args(args: Schema) -> Method {
    Method {
        args,
        result: nul(),
    }
}

/// A method with arguments and a result.
pub fn method_with(args: Schema, result: Schema) -> Method {
    Method { args, result }
}

/// A method with no arguments and a result.
pub fn method_result(result: Schema) -> Method {
    Method {
        args: nul(),
        result,
    }
}

/// A keyed state member's declaration: documents of `schema` by string key, or by address of a host kind.
/// Only a `local` contract has one.
#[derive(Clone, Debug)]
pub struct KeyedMember {
    /// The documents' schema.
    pub schema: Schema,
    /// The host kind its keys are addresses of; `None` for string keys.
    pub key: Option<HostKind>,
}

/// Declares a keyed state member, keyed by strings.
pub fn keyed(schema: Schema) -> KeyedMember {
    KeyedMember { schema, key: None }
}

/// Declares a host-keyed state member, keyed by addresses of `kind`.
pub fn keyed_by(schema: Schema, kind: HostKind) -> KeyedMember {
    KeyedMember {
        schema,
        key: Some(kind),
    }
}

/// An event member's declaration in a `local` contract's flat members: the schema of the JSON values its
/// object emits.
#[derive(Clone, Debug)]
pub struct EventDeclaration {
    /// The values' schema.
    pub schema: Schema,
}

/// Declares an event member of a `local` contract.
pub fn event(schema: Schema) -> EventDeclaration {
    EventDeclaration { schema }
}

/// The argument schemas of a `queries` member's named queries, by query name.
pub type QueryArguments = Vec<(String, Schema)>;

/// A `queries` member's declaration: named queries over one of the object's tables, each with the schema
/// of its arguments, whose rows are values of `item`. Only a `local` contract has one.
#[derive(Clone, Debug)]
pub struct QueriesMember {
    /// The rows' schema.
    pub item: Schema,
    /// Each named query's argument schema.
    pub args: QueryArguments,
}

/// Declares a `queries` member.
pub fn queries(item: Schema, args: QueryArguments) -> QueriesMember {
    QueriesMember { item, args }
}

/// A grantable member's declaration in a `remote` contract: a state or event schema, or a method, that a
/// caller has only if its admission granted it.
#[derive(Clone, Debug)]
pub struct Grantable<M> {
    /// The member the mark wraps.
    pub member: M,
}

/// Marks a member of a `remote` contract as grantable.
pub fn grantable<M>(member: M) -> Grantable<M> {
    Grantable { member }
}

/// A flag's label: a message the access UI renders in the viewer's language.
pub type FlagLabel = MessageData;

#[cfg(test)]
mod tests {
    use super::*;

    fn text(schema: &Schema) -> String {
        dpi_schema::json::stringify(schema.as_value())
    }

    #[test]
    fn a_builder_emits_the_keywords_the_original_emits() {
        assert_eq!(text(&str()), r#"{"type":"string"}"#);
        assert_eq!(
            text(&str_bounds(Bounds::new().min(1.0).max(3.0))),
            r#"{"type":"string","minLength":1,"maxLength":3}"#
        );
        assert_eq!(text(&int()), r#"{"type":"integer"}"#);
        assert_eq!(text(&nul()), r#"{"type":"null"}"#);
        assert_eq!(
            text(&map(str())),
            r#"{"type":"object","patternProperties":{"^.*$":{"type":"string"}}}"#
        );
        assert_eq!(
            text(&one_of(["a", "b"])),
            r#"{"anyOf":[{"type":"string","const":"a"},{"type":"string","const":"b"}]}"#
        );
        assert_eq!(text(&bytes(Bounds::new())), r#"{"type":"bytes"}"#);
        assert_eq!(text(&unknown()), "{}");
    }

    #[test]
    fn an_object_is_closed_and_lists_its_required_fields() {
        let schema = obj([("a", str()), ("b", opt(int()))]);
        assert_eq!(
            text(&schema),
            r#"{"type":"object","properties":{"a":{"type":"string"},"b":{"type":"integer"}},"required":["a"],"additionalProperties":false}"#
        );
    }

    #[test]
    fn an_array_carries_its_items_and_bounds() {
        assert_eq!(
            text(&arr(str(), Bounds::new().max(2.0))),
            r#"{"type":"array","items":{"type":"string"},"maxItems":2}"#
        );
    }

    #[test]
    fn a_method_without_arguments_has_null_on_both_sides() {
        let declaration = method();
        assert_eq!(text(&declaration.args), r#"{"type":"null"}"#);
        assert_eq!(text(&declaration.result), r#"{"type":"null"}"#);
    }
}
