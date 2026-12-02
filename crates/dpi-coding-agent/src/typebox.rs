// The subset of TypeBox that the coding agent's configuration schemas use.
//
// `core/settings-schema.ts` and `core/model-config.ts` build their schemas with `typebox`'s `Type`
// builders and check documents with `Compile(schema).Check`, reporting failures through `Errors()`.
// The workspace has no npm `typebox`, and `dpi-schema` - the port of the other schema library - is not
// a dependency of this crate, so this module carries the builders and the checker those two files
// need. It is a dependency port, not a module of the original: the concept is "a schema is a value,
// and a value is checked against it", which is what `typebox` is.
//
// The keyword set is exactly what those schemas use: `type`, `const`, `enum`, `anyOf`, `minimum`,
// `maximum`, `exclusiveMinimum`, `minLength`, `minItems`, `properties`, `required`,
// `patternProperties`, `items`, `additionalProperties`, and the annotations (`description`, `title`,
// `default`, `deprecated`) that never affect a check.
//
// `modes/interactive/theme/theme-schema.ts` states three things the settings schema did not: a
// string `pattern`, a `title`, and objects whose `additionalProperties` is `false` rather than
// `true`. Two of those are carried as they are. The `pattern` is not: the original compiles it with
// V8, and this crate has no regular-expression dependency, so [`StringPattern`] names the one check
// the ported schemas state and carries the source text the artifact must emit. A second pattern
// would be a second variant, not a regular-expression engine.
//
// Two things are modelled on the runtime rather than on TypeBox's source, because they are what a
// caller sees:
//
//   * **Error text and order.** `Errors()` walks the schema and reports every failing keyword, so a
//     `Type.Literal` string reports both `type` and `const`, a union reports every branch's errors
//     and then its own `anyOf` error, and a nested property reports at its own instance path.
//     [`errors`] reproduces that, because `core/model-config.ts` renders these messages to the user.
//   * **JSON shape.** [`to_json_schema`] writes what `JSON.stringify(schema)` writes: `required`
//     before `properties`, annotations last, a record as `patternProperties: {"^.*$": ...}`. The
//     generated `schemas/settings.schema.json` artifact is built from this text.
//
// `Type.Optional` is a property flag rather than a wrapper: a schema alone cannot say whether its
// containing object requires it.

use dpi_ai_core::{JsNumber, JsonObject, JsonValue};

/// The largest integer a JavaScript number represents exactly, which `nonNegativeSafeInteger` uses
/// as its maximum.
pub const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// The annotations TypeBox accepts on any schema. None of them affect a check.
///
/// Held as an ordered list because the original's artifacts carry them in the order the builder was
/// given them: `Type.Boolean({ description, default })` writes `description` before `default`, and
/// `dpi-ai`'s model schema writes some fields the other way round. The generated
/// `schemas/settings.schema.json` and `schemas/models.schema.json` are compared byte for byte, so
/// the order is part of the contract rather than a detail.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Annotations {
    /// The annotations, in the order they apply.
    pub entries: Vec<Annotation>,
}

/// One annotation.
#[derive(Clone, Debug, PartialEq)]
pub enum Annotation {
    /// `description`: the editor tooltip and the `description` in the generated artifact.
    Description(&'static str),
    /// `title`: the document's title in the generated artifact.
    Title(&'static str),
    /// `default`: what a reader may assume when the member is absent. Part of the artifact only;
    /// TypeBox's `Check` never fills it in.
    Default(JsonValue),
    /// `deprecated`: mark the member as legacy in the artifact.
    Deprecated,
}

/// A string `pattern`, as the ported schemas state one.
///
/// TypeBox compiles a pattern into a V8 regular expression and tests it. This crate has no
/// regular-expression dependency, and exactly one pattern appears in the schemas ported here
/// (`theme-schema.ts`'s theme name), so the pattern is a variant that names it: the check and the
/// artifact's `pattern` text are both stated once, and a second pattern would have to add a variant
/// rather than reach for an engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StringPattern {
    /// `^[^/]+$`: at least one character, and no `/`.
    NoSlashNonEmpty,
}

impl StringPattern {
    /// The source text the artifact states, which is the original's literal.
    #[must_use]
    pub fn source(self) -> &'static str {
        match self {
            StringPattern::NoSlashNonEmpty => "^[^/]+$",
        }
    }

    /// Whether `text` matches. Anchored at both ends, as the source is.
    #[must_use]
    pub fn test(self, text: &str) -> bool {
        match self {
            StringPattern::NoSlashNonEmpty => !text.is_empty() && !text.contains('/'),
        }
    }
}

/// What an object schema says about members it does not declare.
///
/// TypeBox distinguishes "no `additionalProperties` keyword", "`additionalProperties: true`" and
/// "`additionalProperties: false`". The first two accept an undeclared member and differ only in the
/// artifact; the third rejects it, which is what `theme-schema.ts` states for every object it owns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdditionalProperties {
    /// The keyword is absent, which accepts anything undeclared.
    Unstated,
    /// `additionalProperties: true`, which also accepts anything undeclared.
    Open,
    /// `additionalProperties: false`, which rejects an undeclared member.
    Closed,
}

/// A schema node. Each variant is one builder from `settings-schema.ts` or `model-config.ts`.
#[derive(Clone, Debug, PartialEq)]
pub enum Schema {
    /// `Type.Boolean()`.
    Boolean {
        /// Annotations.
        annotations: Annotations,
    },
    /// `Type.String()`.
    String {
        /// `minLength`, which TypeBox stores as a number.
        min_length: Option<f64>,
        /// `pattern`, which TypeBox stores as RegExp source.
        pattern: Option<StringPattern>,
        /// Annotations.
        annotations: Annotations,
    },
    /// `Type.Number()` or `Type.Integer()`; `integer` is the only difference between them.
    Number {
        /// Whether the value must be integral (`Type.Integer`).
        integer: bool,
        /// `minimum`.
        minimum: Option<f64>,
        /// `maximum`.
        maximum: Option<f64>,
        /// `exclusiveMinimum`.
        exclusive_minimum: Option<f64>,
        /// Annotations.
        annotations: Annotations,
    },
    /// `Type.Array(item)`.
    Array {
        /// The item schema.
        items: Box<Schema>,
        /// `minItems`.
        min_items: Option<f64>,
        /// Annotations.
        annotations: Annotations,
    },
    /// `Type.Object({...})`.
    Object {
        /// The declared members, in declaration order. Required members are the non-optional ones.
        properties: Vec<Property>,
        /// What an undeclared member is.
        additional_properties: AdditionalProperties,
        /// Annotations.
        annotations: Annotations,
    },
    /// `Type.Record(Type.String(), values)`, which TypeBox emits as `patternProperties: {"^.*$"}`.
    Record {
        /// The value schema.
        values: Box<Schema>,
        /// Annotations.
        annotations: Annotations,
    },
    /// `Type.Literal(value)`: one constant, with the type keyword its kind implies.
    Literal {
        /// The only accepted value.
        value: JsonValue,
        /// Annotations.
        annotations: Annotations,
    },
    /// A `oneOf` over strings, as `dpi-schema` builds `ModelThinkingLevelSchema`. TypeBox's
    /// `Type.Unsafe` carries it through, so it emits `enum` and checks it as one keyword.
    Enum {
        /// The accepted values.
        values: Vec<&'static str>,
        /// Annotations.
        annotations: Annotations,
    },
    /// `Type.Union([...])`: `anyOf`.
    Union {
        /// The branches.
        members: Vec<Schema>,
        /// Annotations.
        annotations: Annotations,
    },
    /// `Type.Null()`: the JSON `null`.
    Null {
        /// Annotations.
        annotations: Annotations,
    },
    /// `Type.Unknown()`: accepts anything.
    Unknown {
        /// Annotations.
        annotations: Annotations,
    },
    /// `Type.Unsafe<T>()`: an arbitrary JSON Schema, emitted verbatim.
    ///
    /// It exists because a schema can come from outside this crate: an MCP server hands its tool's
    /// `inputSchema` over and the original casts it into TypeBox's `TSchema` unchanged, since a
    /// TypeBox schema *is* a JSON object at runtime. The typed variants above cannot hold such a
    /// schema - `$ref`, `anyOf`, `$defs` and vendor keywords are not in this AST - and dropping
    /// them would hand the model a different schema than the server declared.
    ///
    /// No AST-level check applies to it: [`check`] and [`errors`] report that it cannot be
    /// validated rather than pretending it accepted or rejected the value.
    Unsafe {
        /// The schema, as the provider of it wrote it.
        schema: JsonValue,
    },
}

/// One member of an object schema.
#[derive(Clone, Debug, PartialEq)]
pub struct Property {
    /// The member name.
    pub name: &'static str,
    /// The member's schema.
    pub schema: Schema,
    /// Whether `Type.Optional` wrapped it.
    pub optional: bool,
}

impl Annotations {
    fn description(mut self, text: &'static str) -> Self {
        self.entries.push(Annotation::Description(text));
        self
    }

    fn title(mut self, text: &'static str) -> Self {
        self.entries.push(Annotation::Title(text));
        self
    }

    fn with_default(mut self, value: impl Into<JsonValue>) -> Self {
        self.entries.push(Annotation::Default(value.into()));
        self
    }

    fn deprecated(mut self) -> Self {
        self.entries.push(Annotation::Deprecated);
        self
    }
}

impl Schema {
    /// `Type.Boolean()`.
    #[must_use]
    pub fn boolean() -> Self {
        Self::Boolean {
            annotations: Annotations::default(),
        }
    }

    /// `Type.String()`.
    #[must_use]
    pub fn string() -> Self {
        Self::String {
            min_length: None,
            pattern: None,
            annotations: Annotations::default(),
        }
    }

    /// `Type.String({ pattern })`.
    #[must_use]
    pub fn patterned(pattern: StringPattern) -> Self {
        Self::String {
            min_length: None,
            pattern: Some(pattern),
            annotations: Annotations::default(),
        }
    }

    /// `Type.Number()`.
    #[must_use]
    pub fn number() -> Self {
        Self::Number {
            integer: false,
            minimum: None,
            maximum: None,
            exclusive_minimum: None,
            annotations: Annotations::default(),
        }
    }

    /// `Type.Integer()`.
    #[must_use]
    pub fn integer() -> Self {
        Self::Number {
            integer: true,
            minimum: None,
            maximum: None,
            exclusive_minimum: None,
            annotations: Annotations::default(),
        }
    }

    /// `Type.Array(items)`.
    #[must_use]
    pub fn array(items: Self) -> Self {
        Self::Array {
            items: Box::new(items),
            min_items: None,
            annotations: Annotations::default(),
        }
    }

    /// `Type.Object(properties)`.
    #[must_use]
    pub fn object(properties: Vec<Property>) -> Self {
        Self::Object {
            properties,
            additional_properties: AdditionalProperties::Unstated,
            annotations: Annotations::default(),
        }
    }

    /// `Type.Object(properties, { additionalProperties: false })`, which rejects an undeclared member
    /// and states the keyword in the artifact.
    #[must_use]
    pub fn closed_object(properties: Vec<Property>) -> Self {
        Self::Object {
            properties,
            additional_properties: AdditionalProperties::Closed,
            annotations: Annotations::default(),
        }
    }

    /// `Type.Object(properties, { additionalProperties: true })`, which is how `models.json` spells
    /// its open objects and how `settings.json` states its root.
    #[must_use]
    pub fn open_object(properties: Vec<Property>) -> Self {
        Self::Object {
            properties,
            additional_properties: AdditionalProperties::Open,
            annotations: Annotations::default(),
        }
    }

    /// `Type.Record(Type.String(), values)`.
    #[must_use]
    pub fn record(values: Self) -> Self {
        Self::Record {
            values: Box::new(values),
            annotations: Annotations::default(),
        }
    }

    /// `Type.Literal(value)`.
    #[must_use]
    pub fn literal(value: impl Into<JsonValue>) -> Self {
        Self::Literal {
            value: value.into(),
            annotations: Annotations::default(),
        }
    }

    /// A string `oneOf`, as `dpi-schema` builds an enumerated string type.
    #[must_use]
    pub fn enumeration(values: Vec<&'static str>) -> Self {
        Self::Enum {
            values,
            annotations: Annotations::default(),
        }
    }

    /// `Type.Union(members)`.
    #[must_use]
    pub fn union(members: Vec<Self>) -> Self {
        Self::Union {
            members,
            annotations: Annotations::default(),
        }
    }

    /// `Type.Null()`.
    #[must_use]
    pub fn null() -> Self {
        Self::Null {
            annotations: Annotations::default(),
        }
    }

    /// `Type.Unknown()`.
    #[must_use]
    pub fn unknown() -> Self {
        Self::Unknown {
            annotations: Annotations::default(),
        }
    }

    /// Sets `description`.
    #[must_use]
    pub fn described(self, text: &'static str) -> Self {
        self.map_annotations(|annotations| annotations.description(text))
    }

    /// Sets `default`.
    #[must_use]
    pub fn defaulted(self, value: impl Into<JsonValue>) -> Self {
        self.map_annotations(|annotations| annotations.with_default(value))
    }

    /// Sets `deprecated: true`.
    #[must_use]
    pub fn deprecated(self) -> Self {
        self.map_annotations(Annotations::deprecated)
    }

    /// Sets `title`.
    #[must_use]
    pub fn titled(self, text: &'static str) -> Self {
        self.map_annotations(|annotations| annotations.title(text))
    }

    /// Sets `minLength`.
    #[must_use]
    pub fn min_length(self, limit: impl Into<f64>) -> Self {
        match self {
            Self::String {
                min_length: _,
                pattern,
                annotations,
            } => Self::String {
                min_length: Some(limit.into()),
                pattern,
                annotations,
            },
            other => other,
        }
    }

    /// Sets `minItems`.
    #[must_use]
    pub fn min_items(self, limit: impl Into<f64>) -> Self {
        match self {
            Self::Array {
                items, annotations, ..
            } => Self::Array {
                items,
                min_items: Some(limit.into()),
                annotations,
            },
            other => other,
        }
    }

    /// Sets `minimum`.
    #[must_use]
    pub fn minimum(self, limit: impl Into<f64>) -> Self {
        self.map_number_bound(NumberBound::Minimum, limit.into())
    }

    /// Sets `maximum`.
    #[must_use]
    pub fn maximum(self, limit: impl Into<f64>) -> Self {
        self.map_number_bound(NumberBound::Maximum, limit.into())
    }

    /// Sets `exclusiveMinimum`.
    #[must_use]
    pub fn exclusive_minimum(self, limit: impl Into<f64>) -> Self {
        self.map_number_bound(NumberBound::ExclusiveMinimum, limit.into())
    }

    /// Applies `change` to the annotations of any variant.
    fn map_annotations(self, change: impl FnOnce(Annotations) -> Annotations) -> Self {
        match self {
            Self::Boolean { annotations } => Self::Boolean {
                annotations: change(annotations),
            },
            Self::String {
                min_length,
                pattern,
                annotations,
            } => Self::String {
                min_length,
                pattern,
                annotations: change(annotations),
            },
            Self::Number {
                integer,
                minimum,
                maximum,
                exclusive_minimum,
                annotations,
            } => Self::Number {
                integer,
                minimum,
                maximum,
                exclusive_minimum,
                annotations: change(annotations),
            },
            Self::Array {
                items,
                min_items,
                annotations,
            } => Self::Array {
                items,
                min_items,
                annotations: change(annotations),
            },
            Self::Object {
                properties,
                additional_properties,
                annotations,
            } => Self::Object {
                properties,
                additional_properties,
                annotations: change(annotations),
            },
            Self::Record {
                values,
                annotations,
            } => Self::Record {
                values,
                annotations: change(annotations),
            },
            Self::Literal { value, annotations } => Self::Literal {
                value,
                annotations: change(annotations),
            },
            Self::Enum {
                values,
                annotations,
            } => Self::Enum {
                values,
                annotations: change(annotations),
            },
            Self::Union {
                members,
                annotations,
            } => Self::Union {
                members,
                annotations: change(annotations),
            },
            Self::Null { annotations } => Self::Null {
                annotations: change(annotations),
            },
            Self::Unknown { annotations } => Self::Unknown {
                annotations: change(annotations),
            },
            // A raw schema states its annotations itself, so there is nothing to change.
            Self::Unsafe { schema } => Self::Unsafe { schema },
        }
    }

    /// Applies a numeric bound, which only a number schema can carry.
    fn map_number_bound(self, bound: NumberBound, value: f64) -> Self {
        match self {
            Self::Number {
                integer,
                minimum,
                maximum,
                exclusive_minimum,
                annotations,
            } => match bound {
                NumberBound::Minimum => Self::Number {
                    integer,
                    minimum: Some(value),
                    maximum,
                    exclusive_minimum,
                    annotations,
                },
                NumberBound::Maximum => Self::Number {
                    integer,
                    minimum,
                    maximum: Some(value),
                    exclusive_minimum,
                    annotations,
                },
                NumberBound::ExclusiveMinimum => Self::Number {
                    integer,
                    minimum,
                    maximum,
                    exclusive_minimum: Some(value),
                    annotations,
                },
            },
            other => other,
        }
    }
}

/// Which numeric bound [`Schema::map_number`] is setting.
enum NumberBound {
    Minimum,
    Maximum,
    ExclusiveMinimum,
}

/// A required object member, mirroring `Type.Object`'s implied `required` entry.
#[must_use]
pub fn required(name: &'static str, schema: Schema) -> Property {
    Property {
        name,
        schema,
        optional: false,
    }
}

/// An optional object member, mirroring `Type.Optional`.
#[must_use]
pub fn optional(name: &'static str, schema: Schema) -> Property {
    Property {
        name,
        schema,
        optional: true,
    }
}

/// The keyword parameters one failure carries, mirroring TypeBox's `params`.
#[derive(Clone, Debug, PartialEq)]
pub enum ErrorParams {
    /// No parameters.
    None,
    /// The expected JSON type.
    Type {
        /// `string`, `number`, `integer`, `boolean`, `object` or `array`.
        type_name: &'static str,
    },
    /// The only allowed value of a `const`.
    AllowedValue {
        /// The constant.
        value: JsonValue,
    },
    /// The allowed values of an `enum`.
    AllowedValues {
        /// The values.
        values: Vec<JsonValue>,
    },
    /// A numeric bound.
    Comparison {
        /// `>=`, `<=` or `>`.
        comparison: &'static str,
        /// The bound.
        limit: f64,
    },
    /// A count bound (`minItems`, `minLength`).
    Limit {
        /// The bound.
        limit: f64,
    },
    /// The members a `required` failure is about.
    RequiredProperties {
        /// The missing members, in schema order.
        properties: Vec<&'static str>,
    },
    /// The undeclared members an `additionalProperties: false` failure is about.
    AdditionalProperties {
        /// The undeclared members, in JavaScript property order.
        properties: Vec<String>,
    },
    /// A string's `pattern`.
    Pattern {
        /// The source text, as the schema states it.
        pattern: &'static str,
    },
}

/// One failure of a value against a schema.
#[derive(Clone, Debug, PartialEq)]
pub struct SchemaError {
    /// A JSON Pointer to the failing place, `""` for the value itself, as TypeBox's `instancePath`.
    pub instance_path: String,
    /// The failing keyword.
    pub keyword: &'static str,
    /// The keyword's parameters.
    pub params: ErrorParams,
}

impl SchemaError {
    /// The message TypeBox's localized error table carries for this keyword.
    #[must_use]
    pub fn message(&self) -> String {
        match &self.params {
            ErrorParams::None => match self.keyword {
                "anyOf" => "must match a schema in anyOf".to_owned(),
                "boolean" => "schema is false".to_owned(),
                "raw" => "cannot validate a raw schema".to_owned(),
                _ => "must match the schema".to_owned(),
            },
            ErrorParams::Type { type_name } => format!("must be {type_name}"),
            ErrorParams::AllowedValue { .. } => "must be equal to constant".to_owned(),
            ErrorParams::AllowedValues { .. } => {
                "must be equal to one of the allowed values".to_owned()
            }
            ErrorParams::Comparison { comparison, limit } => {
                format!("must be {comparison} {}", number_text(*limit))
            }
            ErrorParams::Limit { limit } => match self.keyword {
                "minItems" => format!("must not have fewer than {} items", number_text(*limit)),
                _ => format!(
                    "must not have fewer than {} characters",
                    number_text(*limit)
                ),
            },
            ErrorParams::RequiredProperties { properties } => {
                format!("must have required properties {}", properties.join(", "))
            }
            ErrorParams::AdditionalProperties { properties } => {
                // The original's wording names no members: `en_US`'s `additionalProperties` message
                // is a constant, and the members are only in `params`.
                debug_assert!(!properties.is_empty(), "a failure always names a member");
                "must not have additional properties".to_owned()
            }
            ErrorParams::Pattern { pattern } => format!("must match pattern \"{pattern}\""),
        }
    }
}

/// A number as `JSON.stringify` writes it, which is how TypeBox words a bound.
fn number_text(value: f64) -> String {
    JsNumber::new(value).to_json_text()
}

/// Checks a value against a schema, the way `Compile(schema).Check(value)` does.
#[must_use]
pub fn check(schema: &Schema, value: &JsonValue) -> bool {
    errors(schema, value).is_empty()
}

/// Every failure of a value against a schema, in TypeBox's order.
///
/// A union reports every branch's failures and then its own, which is what `Errors()` does; a
/// caller that only needs the verdict uses [`check`].
#[must_use]
pub fn errors(schema: &Schema, value: &JsonValue) -> Vec<SchemaError> {
    let mut out = Vec::new();
    collect_errors(schema, value, "", &mut out);
    out
}

/// Walks one node, appending failures with `path` as the instance path.
fn collect_errors(schema: &Schema, value: &JsonValue, path: &str, out: &mut Vec<SchemaError>) {
    match schema {
        Schema::Boolean { .. } => {
            if !matches!(value, JsonValue::Bool(_)) {
                push_type_error("boolean", path, out);
            }
        }
        Schema::String {
            min_length,
            pattern,
            ..
        } => {
            let JsonValue::String(text) = value else {
                push_type_error("string", path, out);
                return;
            };
            if let Some(limit) = min_length {
                if (text.chars().count() as f64) < *limit {
                    out.push(SchemaError {
                        instance_path: path.to_owned(),
                        keyword: "minLength",
                        params: ErrorParams::Limit { limit: *limit },
                    });
                }
            }
            if let Some(pattern) = pattern {
                if !pattern.test(text) {
                    out.push(SchemaError {
                        instance_path: path.to_owned(),
                        keyword: "pattern",
                        params: ErrorParams::Pattern {
                            pattern: pattern.source(),
                        },
                    });
                }
            }
        }
        Schema::Number {
            integer,
            minimum,
            maximum,
            exclusive_minimum,
            ..
        } => {
            let JsonValue::Number(number) = value else {
                push_type_error(if *integer { "integer" } else { "number" }, path, out);
                return;
            };
            let value = number.get();
            if *integer && value.fract() != 0.0 {
                push_type_error("integer", path, out);
                return;
            }
            if let Some(limit) = minimum {
                if value < *limit {
                    out.push(SchemaError {
                        instance_path: path.to_owned(),
                        keyword: "minimum",
                        params: ErrorParams::Comparison {
                            comparison: ">=",
                            limit: *limit,
                        },
                    });
                }
            }
            if let Some(limit) = maximum {
                if value > *limit {
                    out.push(SchemaError {
                        instance_path: path.to_owned(),
                        keyword: "maximum",
                        params: ErrorParams::Comparison {
                            comparison: "<=",
                            limit: *limit,
                        },
                    });
                }
            }
            if let Some(limit) = exclusive_minimum {
                if value <= *limit {
                    out.push(SchemaError {
                        instance_path: path.to_owned(),
                        keyword: "exclusiveMinimum",
                        params: ErrorParams::Comparison {
                            comparison: ">",
                            limit: *limit,
                        },
                    });
                }
            }
        }
        Schema::Array {
            items, min_items, ..
        } => {
            let JsonValue::Array(values) = value else {
                push_type_error("array", path, out);
                return;
            };
            if let Some(limit) = min_items {
                if (values.len() as f64) < *limit {
                    out.push(SchemaError {
                        instance_path: path.to_owned(),
                        keyword: "minItems",
                        params: ErrorParams::Limit { limit: *limit },
                    });
                }
            }
            for (index, item) in values.iter().enumerate() {
                collect_errors(items, item, &format!("{path}/{index}"), out);
            }
        }
        Schema::Object {
            properties,
            additional_properties,
            ..
        } => {
            let JsonValue::Object(object) = value else {
                push_type_error("object", path, out);
                return;
            };
            let missing: Vec<&'static str> = properties
                .iter()
                .filter(|property| !property.optional && object.get(property.name).is_none())
                .map(|property| property.name)
                .collect();
            if !missing.is_empty() {
                out.push(SchemaError {
                    instance_path: path.to_owned(),
                    keyword: "required",
                    params: ErrorParams::RequiredProperties {
                        properties: missing,
                    },
                });
            }
            // `additionalProperties` is checked after `required` and before the declared members,
            // which is the order `ErrorSchema` composes its conjunction in. Each undeclared member
            // fails the boolean schema `false` on its own, in `Object.keys` order, and the object
            // then reports one `additionalProperties` failure naming them all.
            if *additional_properties == AdditionalProperties::Closed {
                let undeclared: Vec<String> = object
                    .iter_in_property_order()
                    .filter(|(key, _)| !properties.iter().any(|property| property.name == *key))
                    .map(|(key, _)| key.to_owned())
                    .collect();
                for key in &undeclared {
                    out.push(SchemaError {
                        instance_path: format!("{path}/{key}"),
                        keyword: "boolean",
                        params: ErrorParams::None,
                    });
                }
                if !undeclared.is_empty() {
                    out.push(SchemaError {
                        instance_path: path.to_owned(),
                        keyword: "additionalProperties",
                        params: ErrorParams::AdditionalProperties {
                            properties: undeclared,
                        },
                    });
                }
            }
            for property in properties {
                if let Some(child) = object.get(property.name) {
                    collect_errors(
                        &property.schema,
                        child,
                        &format!("{path}/{}", property.name),
                        out,
                    );
                }
            }
        }
        Schema::Record { values, .. } => {
            let JsonValue::Object(object) = value else {
                push_type_error("object", path, out);
                return;
            };
            for (key, child) in object.iter() {
                collect_errors(values, child, &format!("{path}/{key}"), out);
            }
        }
        Schema::Literal {
            value: expected, ..
        } => {
            // TypeBox writes a literal as its type plus `const`, so a value of the wrong type fails
            // both keywords, exactly as the original's error list shows. `Type.Literal(0)` states
            // `number`, so the message is "must be number" even for an integral value.
            if let Some(type_name) = json_type_name(expected) {
                let declared = if type_name == "integer" {
                    "number"
                } else {
                    type_name
                };
                if json_type_name(value) != Some(type_name) {
                    push_type_error(declared, path, out);
                }
            }
            if expected != value {
                out.push(SchemaError {
                    instance_path: path.to_owned(),
                    keyword: "const",
                    params: ErrorParams::AllowedValue {
                        value: expected.clone(),
                    },
                });
            }
        }
        Schema::Enum { values, .. } => {
            let accepted = values
                .iter()
                .any(|candidate| value.as_str() == Some(*candidate));
            if !accepted {
                out.push(SchemaError {
                    instance_path: path.to_owned(),
                    keyword: "enum",
                    params: ErrorParams::AllowedValues {
                        values: values
                            .iter()
                            .map(|text| JsonValue::String((*text).to_owned()))
                            .collect(),
                    },
                });
            }
        }
        Schema::Union { members, .. } => {
            // A passing branch decides the union, and its siblings' failures are discarded: each
            // branch is checked into its own buffer for exactly that reason.
            let mut branch_errors = Vec::new();
            for member in members {
                let mut failures = Vec::new();
                collect_errors(member, value, path, &mut failures);
                if failures.is_empty() {
                    return;
                }
                branch_errors.extend(failures);
            }
            out.extend(branch_errors);
            out.push(SchemaError {
                instance_path: path.to_owned(),
                keyword: "anyOf",
                params: ErrorParams::None,
            });
        }
        Schema::Null { .. } => {
            if !value.is_null() {
                push_type_error("null", path, out);
            }
        }
        Schema::Unknown { .. } => {}
        Schema::Unsafe { .. } => {
            // Not a validation failure: `check` answers false for every value of an unchecked
            // schema, and the error says why instead of claiming the value did not match.
            out.push(SchemaError {
                instance_path: path.to_owned(),
                keyword: "raw",
                params: ErrorParams::None,
            });
        }
    }
}

/// Appends a `type` failure.
fn push_type_error(type_name: &'static str, path: &str, out: &mut Vec<SchemaError>) {
    out.push(SchemaError {
        instance_path: path.to_owned(),
        keyword: "type",
        params: ErrorParams::Type { type_name },
    });
}

/// The JSON type name of a value, as `type` names it. `null` has none in this schema set.
fn json_type_name(value: &JsonValue) -> Option<&'static str> {
    match value {
        JsonValue::Null => None,
        JsonValue::Bool(_) => Some("boolean"),
        JsonValue::Number(number) => Some(if number.get().fract() == 0.0 {
            "integer"
        } else {
            "number"
        }),
        JsonValue::String(_) => Some("string"),
        JsonValue::Array(_) => Some("array"),
        JsonValue::Object(_) => Some("object"),
    }
}

/// Which of an object schema's two list members is written first.
///
/// The original has two builders and they disagree: TypeBox's `Type.Object` writes `required`
/// before `properties`, dpi-schema's `obj()` writes `properties` before `required`. Both appear in
/// the crate's artifacts, so the order is stated per schema rather than fixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberOrder {
    /// TypeBox's `Type.Object`: `{"type":"object","required":[…],"properties":{…}}`.
    RequiredFirst,
    /// dpi-schema's `obj()`: `{"type":"object","properties":{…},"required":[…]}`.
    PropertiesFirst,
}

/// The schema as `JSON.stringify` writes it, laid out the way TypeBox's builder does.
#[must_use]
pub fn to_json_schema(schema: &Schema) -> JsonValue {
    to_json_schema_ordered(schema, MemberOrder::RequiredFirst)
}

/// The schema as `JSON.stringify` writes it: the shape's keywords first, in the order the builder
/// that produced it lays them out, then `description`, `default` and `deprecated`.
#[must_use]
pub fn to_json_schema_ordered(schema: &Schema, member_order: MemberOrder) -> JsonValue {
    // `Type.Unsafe` carries no shape of its own: the value it holds is the schema.
    if let Schema::Unsafe { schema } = schema {
        return schema.clone();
    }
    let mut object = JsonObject::new();
    let annotations = annotations_of(schema);
    // TypeBox writes `additionalProperties` from the options object it was given, after the shape's
    // keywords and after the annotations. Every ported schema passes it last, so it is written last
    // here; the settings root's `true` and the theme schema's `false` both land in that position.
    let mut undeclared_policy = AdditionalProperties::Unstated;
    match schema {
        Schema::Boolean { .. } => {
            object.insert("type", "boolean");
        }
        Schema::String {
            min_length,
            pattern,
            ..
        } => {
            object.insert("type", "string");
            if let Some(limit) = min_length {
                object.insert("minLength", JsonValue::from(*limit));
            }
            if let Some(pattern) = pattern {
                object.insert("pattern", pattern.source());
            }
        }
        Schema::Number {
            integer,
            minimum,
            maximum,
            exclusive_minimum,
            ..
        } => {
            object.insert("type", if *integer { "integer" } else { "number" });
            if let Some(limit) = minimum {
                object.insert("minimum", JsonValue::from(*limit));
            }
            if let Some(limit) = maximum {
                object.insert("maximum", JsonValue::from(*limit));
            }
            if let Some(limit) = exclusive_minimum {
                object.insert("exclusiveMinimum", JsonValue::from(*limit));
            }
        }
        Schema::Array {
            items, min_items, ..
        } => {
            object.insert("type", "array");
            object.insert("items", to_json_schema_ordered(items, member_order));
            if let Some(limit) = min_items {
                object.insert("minItems", JsonValue::from(*limit));
            }
        }
        Schema::Object {
            properties,
            additional_properties,
            ..
        } => {
            object.insert("type", "object");
            let required: Vec<&str> = properties
                .iter()
                .filter(|property| !property.optional)
                .map(|property| property.name)
                .collect();
            // Two builders produce these schemas and they lay an object out differently: TypeBox's
            // `Type.Object` writes `required` before `properties`, dpi-schema's `obj()` writes
            // `properties` before `required`. `models.json` and `settings.json` are built by the
            // first ([`crate::settings_schema`], [`crate::model_config`]); the schemas
            // [`crate::dpi_ai_schemas`] re-exports are built by the second, so which order applies is
            // the caller's to state.
            if member_order == MemberOrder::RequiredFirst && !required.is_empty() {
                object.insert("required", required_list(&required));
            }
            let mut members = JsonObject::new();
            for property in properties {
                members.insert(
                    property.name,
                    to_json_schema_ordered(&property.schema, member_order),
                );
            }
            object.insert("properties", JsonValue::Object(members));
            if member_order == MemberOrder::PropertiesFirst && !required.is_empty() {
                object.insert("required", required_list(&required));
            }
            undeclared_policy = *additional_properties;
        }
        Schema::Record { values, .. } => {
            object.insert("type", "object");
            let mut patterns = JsonObject::new();
            patterns.insert("^.*$", to_json_schema_ordered(values, member_order));
            object.insert("patternProperties", JsonValue::Object(patterns));
        }
        Schema::Literal { value, .. } => {
            if let Some(type_name) = json_type_name(value) {
                // A number literal states `number`, not `integer`: `Type.Literal(0)` emits
                // `{"type":"number","const":0}`.
                object.insert(
                    "type",
                    if type_name == "integer" {
                        "number"
                    } else {
                        type_name
                    },
                );
            }
            object.insert("const", value.clone());
        }
        Schema::Enum { values, .. } => {
            object.insert(
                "enum",
                JsonValue::Array(
                    values
                        .iter()
                        .map(|text| JsonValue::String((*text).to_owned()))
                        .collect(),
                ),
            );
        }
        Schema::Union { members, .. } => {
            object.insert(
                "anyOf",
                JsonValue::Array(
                    members
                        .iter()
                        .map(|member| to_json_schema_ordered(member, member_order))
                        .collect(),
                ),
            );
        }
        Schema::Null { .. } => {
            object.insert("type", "null");
        }
        Schema::Unknown { .. } => {}
        // Returned above, before the object is built.
        Schema::Unsafe { .. } => {}
    }
    for entry in &annotations.entries {
        match entry {
            Annotation::Description(text) => object.insert("description", *text),
            Annotation::Title(text) => object.insert("title", *text),
            Annotation::Default(value) => object.insert("default", value.clone()),
            Annotation::Deprecated => object.insert("deprecated", true),
        }
    }
    match undeclared_policy {
        AdditionalProperties::Unstated => {}
        AdditionalProperties::Open => object.insert("additionalProperties", true),
        AdditionalProperties::Closed => object.insert("additionalProperties", false),
    }
    JsonValue::Object(object)
}

/// A `required` member's value.
fn required_list(names: &[&str]) -> JsonValue {
    JsonValue::Array(
        names
            .iter()
            .map(|name| JsonValue::String((*name).to_owned()))
            .collect(),
    )
}

/// The annotations of any node.
fn annotations_of(schema: &Schema) -> &Annotations {
    match schema {
        Schema::Boolean { annotations }
        | Schema::String { annotations, .. }
        | Schema::Number { annotations, .. }
        | Schema::Array { annotations, .. }
        | Schema::Object { annotations, .. }
        | Schema::Record { annotations, .. }
        | Schema::Literal { annotations, .. }
        | Schema::Enum { annotations, .. }
        | Schema::Union { annotations, .. }
        | Schema::Null { annotations }
        | Schema::Unknown { annotations } => annotations,
        // A raw schema states its own annotations, so there is nothing of this AST's to return.
        Schema::Unsafe { .. } => &UNCHECKED_ANNOTATIONS,
    }
}

/// The annotations of a [`Schema::Unsafe`] node, which carries none of its own.
static UNCHECKED_ANNOTATIONS: Annotations = Annotations {
    entries: Vec::new(),
};

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &str) -> JsonValue {
        JsonValue::parse(text).expect("the test text is JSON")
    }

    #[test]
    fn a_literal_reports_its_type_and_its_constant() {
        let schema = Schema::union(vec![Schema::boolean(), Schema::literal("header")]);
        let errors = errors(&schema, &value("3"));
        let summary: Vec<(&str, String)> = errors
            .iter()
            .map(|error| (error.keyword, error.message()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("type", "must be boolean".to_owned()),
                ("type", "must be string".to_owned()),
                ("const", "must be equal to constant".to_owned()),
                ("anyOf", "must match a schema in anyOf".to_owned()),
            ]
        );
        assert_eq!(errors[0].instance_path, "");
    }

    #[test]
    fn a_required_member_is_reported_at_its_parent() {
        let schema = Schema::object(vec![required("source", Schema::string())]);
        let errors = errors(&schema, &value("{}"));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].keyword, "required");
        assert_eq!(errors[0].message(), "must have required properties source");
        assert_eq!(errors[0].instance_path, "");
    }

    #[test]
    fn the_emitted_schema_writes_required_before_properties() {
        let schema = Schema::object(vec![
            required("source", Schema::string()),
            optional("autoload", Schema::boolean().defaulted(false)),
        ]);
        assert_eq!(
            to_json_schema(&schema).to_json_text(),
            r#"{"type":"object","required":["source"],"properties":{"source":{"type":"string"},"autoload":{"type":"boolean","default":false}}}"#
        );
    }

    #[test]
    fn an_open_root_states_additional_properties() {
        let schema = Schema::open_object(vec![optional("theme", Schema::string())]);
        assert_eq!(
            to_json_schema(&schema).to_json_text(),
            r#"{"type":"object","properties":{"theme":{"type":"string"}},"additionalProperties":true}"#
        );
    }

    #[test]
    fn record_values_are_checked_per_key() {
        let schema = Schema::record(Schema::string());
        let errors = errors(&schema, &value(r#"{"a":"x","b":2}"#));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].instance_path, "/b");
    }

    #[test]
    fn a_number_literal_states_number_not_integer() {
        assert_eq!(
            to_json_schema(&Schema::literal(0_i64)).to_json_text(),
            r#"{"type":"number","const":0}"#
        );
    }
}
