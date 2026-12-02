// Schema builders: short functions that return plain JSON Schema.
//
// The original's builders do two things: they emit a JSON Schema object, and they carry the static
// TypeScript type of the values that schema accepts, so `Static<typeof S>` is a `string`, a
// `{ path: string; offset?: number }` or a union of tagged branches. Rust has no type extraction, so
// only the first half maps: every builder here returns a [`Schema`] - the JSON Schema - and a caller
// who writes `obj(...)` already has the Rust type it wants. What the builders still buy is correctness
// of the emitted schema: the `required` list, `additionalProperties: false`, `prefixItems` with
// `items: false` and `minItems`, the `anyOf` of a nullable, and the `$id`/`$ref` pair of a recursive
// schema, each of which is easy to get wrong by hand and is checked by `tests/builders.rs`.
//
// Every builder also accepts annotations - `title`, `description`, `examples`, `deprecated`, `default` -
// which never change what the schema accepts.

use std::rc::Rc;

use crate::json::stringify;
use crate::value::{Object, Value};

/// A JSON Schema object, as a builder produces it.
///
/// The original brands its builder results at the type level only; at run time they are ordinary
/// objects that `JSON.stringify` and `compile()` accept. This is those objects, and nothing else.
#[derive(Clone, Debug)]
pub struct Schema {
    object: Rc<Object>,
}

impl Schema {
    /// A schema from keywords, in the order given.
    pub fn new<I, K>(keywords: I) -> Schema
    where
        I: IntoIterator<Item = (K, Value)>,
        K: Into<Rc<str>>,
    {
        let mut object = Object::default();
        for (key, value) in keywords {
            object.insert(key.into(), value);
        }
        Schema {
            object: Rc::new(object),
        }
    }

    /// The schema's keywords.
    pub fn object(&self) -> &Rc<Object> {
        &self.object
    }

    /// The schema as a [`Value`].
    pub fn value(&self) -> Value {
        Value::Object(Rc::clone(&self.object))
    }

    /// The schema as JSON text, with JavaScript's property order and formatting.
    pub fn to_json(&self) -> String {
        stringify(&self.value())
    }

    /// The schema as a [`JsonSchema`](crate::schema::JsonSchema), ready to compile.
    pub fn json_schema(&self) -> crate::schema::JsonSchema {
        crate::schema::JsonSchema::Object(Rc::clone(&self.object))
    }
}

impl From<Schema> for crate::schema::JsonSchema {
    fn from(schema: Schema) -> crate::schema::JsonSchema {
        schema.json_schema()
    }
}

impl From<&Schema> for crate::schema::JsonSchema {
    fn from(schema: &Schema) -> crate::schema::JsonSchema {
        schema.json_schema()
    }
}

/// The annotations every builder accepts. They describe the schema and never change what it accepts.
#[derive(Clone, Debug, Default)]
pub struct Annotations {
    /// A short label.
    pub title: Option<String>,
    /// A description, which a tool definition shows to a model.
    pub description: Option<String>,
    /// Example values.
    pub examples: Vec<Value>,
    /// Whether the schema is deprecated.
    pub deprecated: Option<bool>,
    /// A default value. An annotation: validation never inserts it.
    pub default: Option<Value>,
}

impl Annotations {
    /// No annotations.
    pub fn new() -> Annotations {
        Annotations {
            title: None,
            description: None,
            examples: Vec::new(),
            deprecated: None,
            default: None,
        }
    }

    /// Sets the title.
    pub fn title(mut self, title: impl Into<String>) -> Annotations {
        self.title = Some(title.into());
        self
    }

    /// Sets the description.
    pub fn description(mut self, description: impl Into<String>) -> Annotations {
        self.description = Some(description.into());
        self
    }

    /// Adds one example.
    pub fn example(mut self, example: Value) -> Annotations {
        self.examples.push(example);
        self
    }

    /// Adds examples.
    pub fn examples(mut self, examples: impl IntoIterator<Item = Value>) -> Annotations {
        self.examples.extend(examples);
        self
    }

    /// Marks the schema deprecated.
    pub fn deprecated(mut self, deprecated: bool) -> Annotations {
        self.deprecated = Some(deprecated);
        self
    }

    /// Sets a default value.
    pub fn default(mut self, value: Value) -> Annotations {
        self.default = Some(value);
        self
    }
}

/// Length bounds of a string, an array or bytes.
#[derive(Clone, Debug, Default)]
pub struct LengthBounds {
    /// The smallest allowed length.
    pub min_length: Option<u32>,
    /// The largest allowed length.
    pub max_length: Option<u32>,
}

impl LengthBounds {
    /// No bounds.
    pub fn new() -> LengthBounds {
        LengthBounds {
            min_length: None,
            max_length: None,
        }
    }

    /// Sets the smallest allowed length.
    pub fn min(mut self, min: u32) -> LengthBounds {
        self.min_length = Some(min);
        self
    }

    /// Sets the largest allowed length.
    pub fn max(mut self, max: u32) -> LengthBounds {
        self.max_length = Some(max);
        self
    }
}

/// Bounds of a number.
#[derive(Clone, Debug, Default)]
pub struct NumberBounds {
    /// An inclusive lower bound.
    pub minimum: Option<Value>,
    /// An inclusive upper bound.
    pub maximum: Option<Value>,
    /// An exclusive lower bound.
    pub exclusive_minimum: Option<Value>,
    /// An exclusive upper bound.
    pub exclusive_maximum: Option<Value>,
    /// A divisor the value must be a multiple of.
    pub multiple_of: Option<Value>,
}

impl NumberBounds {
    /// No bounds.
    pub fn new() -> NumberBounds {
        NumberBounds {
            minimum: None,
            maximum: None,
            exclusive_minimum: None,
            exclusive_maximum: None,
            multiple_of: None,
        }
    }

    /// Sets the inclusive lower bound.
    pub fn minimum(mut self, value: Value) -> NumberBounds {
        self.minimum = Some(value);
        self
    }

    /// Sets the inclusive upper bound.
    pub fn maximum(mut self, value: Value) -> NumberBounds {
        self.maximum = Some(value);
        self
    }

    /// Sets the exclusive lower bound.
    pub fn exclusive_minimum(mut self, value: Value) -> NumberBounds {
        self.exclusive_minimum = Some(value);
        self
    }

    /// Sets the exclusive upper bound.
    pub fn exclusive_maximum(mut self, value: Value) -> NumberBounds {
        self.exclusive_maximum = Some(value);
        self
    }

    /// Sets the divisor.
    pub fn multiple_of(mut self, value: Value) -> NumberBounds {
        self.multiple_of = Some(value);
        self
    }

    fn apply(&self, keywords: &mut Vec<(&'static str, Value)>) {
        push_if_some(keywords, "minimum", &self.minimum);
        push_if_some(keywords, "maximum", &self.maximum);
        push_if_some(keywords, "exclusiveMinimum", &self.exclusive_minimum);
        push_if_some(keywords, "exclusiveMaximum", &self.exclusive_maximum);
        push_if_some(keywords, "multipleOf", &self.multiple_of);
    }
}

/// A string, with optional length bounds (in code points), a pattern and a format.
pub fn str(
    annotations: Annotations,
    bounds: LengthBounds,
    pattern: Option<&str>,
    format: Option<&str>,
) -> Schema {
    let mut keywords = vec![("type", Value::string("string"))];
    if let Some(min) = bounds.min_length {
        keywords.push(("minLength", number(f64::from(min))));
    }
    if let Some(max) = bounds.max_length {
        keywords.push(("maxLength", number(f64::from(max))));
    }
    if let Some(pattern) = pattern {
        keywords.push(("pattern", Value::string(pattern)));
    }
    if let Some(format) = format {
        keywords.push(("format", Value::string(format)));
    }
    finish(keywords, annotations)
}

/// A number within optional bounds. The value type is `number`.
pub fn num(annotations: Annotations, bounds: NumberBounds) -> Schema {
    let mut keywords = vec![("type", Value::string("number"))];
    bounds.apply(&mut keywords);
    finish(keywords, annotations)
}

/// An integer within optional bounds. The value type is `integer`, which a double can still hold.
pub fn int(annotations: Annotations, bounds: NumberBounds) -> Schema {
    let mut keywords = vec![("type", Value::string("integer"))];
    bounds.apply(&mut keywords);
    finish(keywords, annotations)
}

/// A bigint within optional bounds: `{ type: "bigint" }`, TypeBox's `Type.BigInt`.
///
/// An extension for values that never pass through JSON, such as a 64-bit integer a Parquet reader
/// decodes. Bounds are [`Value::BigInt`].
pub fn bigint(annotations: Annotations, bounds: NumberBounds) -> Schema {
    let mut keywords = vec![("type", Value::string("bigint"))];
    bounds.apply(&mut keywords);
    finish(keywords, annotations)
}

/// A boolean. The value type is `boolean`.
pub fn bool(annotations: Annotations) -> Schema {
    finish(vec![("type", Value::string("boolean"))], annotations)
}

/// `null`. The value type is `null`.
pub fn nul(annotations: Annotations) -> Schema {
    finish(vec![("type", Value::string("null"))], annotations)
}

/// Any value: `{}`, or the annotations alone when there are any.
pub fn unknown(annotations: Annotations) -> Schema {
    finish(Vec::new(), annotations)
}

/// Exactly `value` (a string, number, boolean or null). The value type is that literal.
pub fn lit(value: Value, annotations: Annotations) -> Schema {
    finish(vec![("const", value)], annotations)
}

/// One of the given values: `{ enum: [...] }`.
pub fn one_of(values: Vec<Value>, annotations: Annotations) -> Schema {
    finish(vec![("enum", Value::array(values))], annotations)
}

/// Any of the given schemas.
///
/// A union of objects tagged by a `lit()` property (`{ kind: lit("text") }`) is checked by the tag:
/// only the branch it selects runs, and its errors are the ones reported. That is the compiler's
/// doing, not the builder's; the emitted schema is a plain `anyOf`.
pub fn union(schemas: Vec<Schema>, annotations: Annotations) -> Schema {
    let branches: Vec<Value> = schemas.into_iter().map(|schema| schema.value()).collect();
    finish(vec![("anyOf", Value::array(branches))], annotations)
}

/// `schema` or `null`.
pub fn nullable(schema: Schema, annotations: Annotations) -> Schema {
    finish(
        vec![(
            "anyOf",
            Value::array([
                schema.value(),
                Schema::new([("type", Value::string("null"))]).value(),
            ]),
        )],
        annotations,
    )
}

/// An array of `items`, with optional length bounds and unique items.
pub fn arr(
    items: Schema,
    annotations: Annotations,
    bounds: LengthBounds,
    unique_items: bool,
) -> Schema {
    let mut keywords = vec![("type", Value::string("array")), ("items", items.value())];
    if let Some(min) = bounds.min_length {
        keywords.push(("minItems", number(f64::from(min))));
    }
    if let Some(max) = bounds.max_length {
        keywords.push(("maxItems", number(f64::from(max))));
    }
    if unique_items {
        keywords.push(("uniqueItems", Value::Bool(true)));
    }
    finish(keywords, annotations)
}

/// A fixed-length array whose items match `items` in order: `prefixItems`, `items: false` and
/// `minItems: <len>`, which is a closed tuple.
pub fn tuple(items: Vec<Schema>, annotations: Annotations) -> Schema {
    let length = items.len() as f64;
    let prefixes: Vec<Value> = items.into_iter().map(|schema| schema.value()).collect();
    finish(
        vec![
            ("type", Value::string("array")),
            ("prefixItems", Value::array(prefixes)),
            ("items", Value::Bool(false)),
            ("minItems", number(length)),
        ],
        annotations,
    )
}

/// An object with string keys and values of `value` (a record).
pub fn map(value: Schema, annotations: Annotations) -> Schema {
    finish(
        vec![
            ("type", Value::string("object")),
            ("additionalProperties", value.value()),
        ],
        annotations,
    )
}

/// `schema` as given, for values the builders cannot express.
///
/// The original's `unsafe<T>` asserts a static type that nothing checks. Here it is an identity: it
/// documents that the schema was written by hand and that no builder produced it.
pub fn unsafe_schema(schema: Schema) -> Schema {
    schema
}

/// A schema that contains itself, as a tree's children are trees: `build` receives `{ $ref: id }`.
///
/// The original needs the type spelled out because TypeScript cannot infer a recursive type; here the
/// `id` becomes the schema's `$id` and the reference target, so it must be unique among the recursive
/// schemas within one schema. It is the counterpart of TypeBox's `Type.Cyclic` + `Type.Ref`, with other
/// JSON: an `$id` on the schema and a root `$ref` instead of `$defs`.
pub fn recursive(id: &str, build: impl FnOnce(Schema) -> Schema) -> Schema {
    let reference = Schema::new([("$ref", Value::string(id))]);
    let inner = build(reference);
    let mut keywords: Vec<(Rc<str>, Value)> = inner
        .object()
        .iter()
        .filter(|(key, _)| &**key != "$id")
        .map(|(key, value)| (Rc::clone(key), value.clone()))
        .collect();
    // `$id` goes last, as the original's spread order puts it.
    keywords.push((Rc::from("$id"), Value::string(id)));
    Schema::new(keywords)
}

/// A `Uint8Array` with optional length bounds: `{ type: "bytes" }`, an extension for values that never
/// pass through JSON.
pub fn bytes(annotations: Annotations, bounds: LengthBounds) -> Schema {
    let mut keywords = vec![("type", Value::string("bytes"))];
    if let Some(min) = bounds.min_length {
        keywords.push(("minLength", number(f64::from(min))));
    }
    if let Some(max) = bounds.max_length {
        keywords.push(("maxLength", number(f64::from(max))));
    }
    finish(keywords, annotations)
}

/// An optional property of [`obj`]: `{ name: opt(str()) }` may omit `name` or set it to `undefined`.
///
/// The original marks this with a class instance; here it is a wrapper the `obj` builder unwraps, which
/// carries the same information without a builder-specific trait.
#[derive(Clone, Debug)]
pub struct Optional {
    schema: Schema,
}

/// Marks an [`obj`] property as optional.
pub fn opt(schema: Schema) -> Optional {
    Optional { schema }
}

impl Optional {
    /// The wrapped schema.
    pub fn schema(self) -> Schema {
        self.schema
    }
}

/// One property of [`obj`].
///
/// The original distinguishes `Schema` from `opt(Schema)` by an `instanceof` check; a Rust `obj` takes
/// an enum so the distinction is in the type.
#[derive(Clone, Debug)]
pub enum Property {
    /// A required property.
    Required(Schema),
    /// An optional property, from [`opt`].
    Optional(Schema),
}

impl From<Schema> for Property {
    fn from(schema: Schema) -> Property {
        Property::Required(schema)
    }
}

impl From<Optional> for Property {
    fn from(optional: Optional) -> Property {
        Property::Optional(optional.schema)
    }
}

/// A closed object: the given properties (required unless [`opt`]) and no others.
///
/// `open: true` allows other properties, as tool schemas from other systems often do; the default is
/// `additionalProperties: false`, and `required` is omitted entirely when every property is optional.
pub fn obj<I, K>(properties: I, open: bool, annotations: Annotations) -> Schema
where
    I: IntoIterator<Item = (K, Property)>,
    K: Into<Rc<str>>,
{
    let mut object = Object::default();
    let mut required = Vec::new();
    for (name, property) in properties {
        let name: Rc<str> = name.into();
        match property {
            Property::Required(schema) => {
                required.push(Value::string(Rc::clone(&name)));
                object.insert(name, schema.value());
            }
            Property::Optional(schema) => {
                object.insert(name, schema.value());
            }
        }
    }
    let mut keywords = vec![("type", Value::string("object"))];
    keywords.push(("properties", Value::Object(Rc::new(object))));
    if !required.is_empty() {
        keywords.push(("required", Value::array(required)));
    }
    if !open {
        keywords.push(("additionalProperties", Value::Bool(false)));
    }
    finish(keywords, annotations)
}

/// Appends annotations after the assertion keywords, as the original's object spreads do, and omits an
/// empty `examples` list so a schema without annotations stays minimal.
fn finish(mut keywords: Vec<(&'static str, Value)>, annotations: Annotations) -> Schema {
    if let Some(title) = annotations.title {
        keywords.push(("title", Value::string(title)));
    }
    if let Some(description) = annotations.description {
        keywords.push(("description", Value::string(description)));
    }
    if !annotations.examples.is_empty() {
        keywords.push(("examples", Value::array(annotations.examples)));
    }
    if let Some(deprecated) = annotations.deprecated {
        keywords.push(("deprecated", Value::Bool(deprecated)));
    }
    if let Some(default) = annotations.default {
        keywords.push(("default", default));
    }
    Schema::new(keywords)
}

fn push_if_some(
    keywords: &mut Vec<(&'static str, Value)>,
    key: &'static str,
    value: &Option<Value>,
) {
    if let Some(value) = value {
        keywords.push((key, value.clone()));
    }
}

/// A number keyword's value from an `f64`, which is what a bound normally is.
pub fn number(value: f64) -> Value {
    Value::Number(value)
}

/// A number keyword's value from an integer.
pub fn integer(value: impl Into<i64>) -> Value {
    Value::Number(value.into() as f64)
}

/// A bigint keyword's value, `Type.BigInt`'s bound form: `big("5")` is `5n`.
pub fn big(text: &str) -> Value {
    crate::json::bigint_value(
        crate::bigint::BigInt::parse(text).unwrap_or_else(crate::bigint::BigInt::zero),
    )
}
