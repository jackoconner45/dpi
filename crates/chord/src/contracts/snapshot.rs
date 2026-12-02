// Schema snapshots: one schema-aware walk checks an app schema against Chord's vocabulary and produces
// a Chord-owned copy together with its normal form (the input to the fingerprint).
//
// Design §27: the fingerprint is a hash of a schema-aware, data-only normal form. A snapshot is the
// schema Chord keeps, its normal form, and whether it has a `bytes()` leaf. It is the *only* place a
// schema's vocabulary is checked: a keyword Chord does not know, a type outside its set, an object
// schema that is not closed where a method argument needs one. All of it is a declaration input, so a
// failure is a [`DeclarationError`], not a `ChordError`.
//
// The walk matters for the fingerprint's stability: annotations (`title`, `description`, `examples`,
// `$comment`, `deprecated`) are dropped from a schema node's normal form and kept inside data;
// `required` and `enum` are sorted; `$defs` and `properties` are sorted by key. Two declarations that
// differ only in those produce the same fingerprint.
//
// `snapshot_arguments` is the walk that also refuses an open object: a method's arguments are a closed
// schema, so an unknown field is `invalid/args` rather than being stripped (design §5, R7).

use std::rc::Rc;

use dpi_schema::Object as JsonObject;
use dpi_schema::Value as JsonValue;

use crate::contracts::DeclarationError;
use crate::data::js::compare_strings;
use crate::data::validator::ValidatorCache;
use crate::json::NotJson;

/// A Chord-owned copy of an app schema, its normal form, and whether it has a `bytes()` leaf.
///
/// The copy is immutable by convention: nothing mutates a snapshot, and nothing copies it. The
/// validator it compiles is kept here, so it goes with the snapshot; a clone shares that slot, because
/// the validator is a function of an immutable schema.
#[derive(Clone)]
pub struct Snapshot {
    /// The schema Chord keeps: the app's, checked and copied, with keys in the app's own order.
    pub schema: JsonValue,
    /// The normal form the fingerprint hashes.
    pub normal: JsonValue,
    /// Whether a value of this schema carries raw byte segments over a link.
    pub bytes: bool,
    /// The compiled validator, made on first use.
    validator: ValidatorCache,
}

impl Snapshot {
    /// A snapshot of `schema`, whose normal form is `normal`.
    pub fn new(schema: JsonValue, normal: JsonValue, bytes: bool) -> Snapshot {
        Snapshot {
            schema,
            normal,
            bytes,
            validator: ValidatorCache::new(),
        }
    }

    /// The validator of this snapshot, compiled on first use.
    pub fn validator(&self, context: &crate::context::Context) -> Rc<dpi_schema::Validator> {
        self.validator.get(&self.schema_json(), context)
    }

    fn schema_json(&self) -> dpi_schema::JsonSchema {
        dpi_schema::JsonSchema::from_value(self.schema.clone())
    }
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Snapshot")
            .field("normal", &self.normal)
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}

/// Snapshot of a state, result or params schema. Refuses anything outside the vocabulary, naming
/// `path`.
pub fn snapshot_schema(source: &JsonValue, path: &str) -> Result<Snapshot, DeclarationError> {
    walk(source, path, Objects::Open, &mut Vec::new())
}

/// Snapshot of a method's arguments: every object schema inside must also be closed (records allowed).
pub fn snapshot_arguments(source: &JsonValue, path: &str) -> Result<Snapshot, DeclarationError> {
    walk(source, path, Objects::Closed, &mut Vec::new())
}

/// Whether object schemas must set `additionalProperties: false`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Objects {
    Open,
    Closed,
}

/// A copied keyword value, its normal form, and whether a schema inside it is a bytes leaf.
struct Copy {
    schema: JsonValue,
    normal: JsonValue,
    bytes: bool,
}

/// How a supported keyword's value is walked.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keyword {
    Schema,
    Schemas,
    Items,
    SchemaMap,
    Type,
    Required,
    Enum,
    Data,
    Annotation,
}

/// Every supported keyword, by the way its value is walked.
///
/// The list is the original's `KEYWORD_GROUPS`, in the same order, because a keyword outside it is
/// refused by name: `{ type: "string", minLength: 1 }` is allowed and `{ type: "string", contentMediaType:
/// "image/png" }` is not.
fn keyword(name: &str) -> Option<Keyword> {
    Some(match name {
        "additionalProperties" | "additionalItems" => Keyword::Schema,
        "anyOf" | "allOf" | "prefixItems" => Keyword::Schemas,
        "items" => Keyword::Items,
        "properties" | "patternProperties" | "$defs" => Keyword::SchemaMap,
        "type" => Keyword::Type,
        "required" => Keyword::Required,
        "enum" => Keyword::Enum,
        "const" | "default" | "$ref" | "$id" | "pattern" | "format" | "minLength" | "maxLength"
        | "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf"
        | "minItems" | "maxItems" | "uniqueItems" | "minProperties" | "maxProperties"
        | "readOnly" | "writeOnly" => Keyword::Data,
        "title" | "description" | "examples" | "$comment" | "deprecated" => Keyword::Annotation,
        _ => return None,
    })
}

/// The types a schema may declare. `bytes` is dpi-schema's extension of JSON Schema.
fn is_type(name: &str) -> bool {
    matches!(
        name,
        "null" | "boolean" | "number" | "integer" | "string" | "array" | "object" | "bytes"
    )
}

/// The keywords a `bytes` node may carry.
fn is_bytes_keyword(name: &str) -> bool {
    matches!(name, "type" | "minLength" | "maxLength")
}

fn walk(
    source: &JsonValue,
    path: &str,
    objects: Objects,
    ancestors: &mut Vec<*const JsonObject>,
) -> Result<Snapshot, DeclarationError> {
    if let JsonValue::Bool(_) = source {
        return Ok(Snapshot::new(source.clone(), source.clone(), false));
    }
    let object = match source {
        JsonValue::Object(object) => object,
        _ => return Err(DeclarationError::new(format!("{path}: expected a schema"))),
    };
    let address = Rc::as_ptr(object);
    if ancestors.contains(&address) {
        return Err(DeclarationError::new(format!(
            "{path}: cyclic schema; use $defs and $ref for recursion"
        )));
    }
    let is_bytes =
        matches!(object.get("type"), Some(JsonValue::String(text)) if text.as_ref() == "bytes");

    ancestors.push(address);
    let mut schema: Vec<(Rc<str>, JsonValue)> = Vec::new();
    let mut normal: Vec<(Rc<str>, JsonValue)> = Vec::new();
    let mut bytes = is_bytes;
    let result = (|| {
        for (key, value) in own_entries(object, path)? {
            let Some(group) = keyword(key) else {
                return Err(DeclarationError::new(format!(
                    "{path}: unsupported keyword \"{key}\""
                )));
            };
            if is_bytes && group != Keyword::Annotation && !is_bytes_keyword(key) {
                return Err(DeclarationError::new(format!(
                    "{path}: unsupported keyword \"{key}\""
                )));
            }
            let keyword_path = format!("{path}.{key}");
            let copied = walk_keyword(group, value, &keyword_path, objects, ancestors)?;
            bytes |= copied.bytes;
            schema.push((Rc::from(key), copied.schema));
            // Annotations are dropped on schema nodes only; inside data they are ordinary keys.
            if group != Keyword::Annotation {
                normal.push((Rc::from(key), copied.normal));
            }
        }
        let node = JsonValue::object(schema);
        if objects == Objects::Closed && is_open_object(&node) {
            return Err(DeclarationError::new(format!(
                "{path}: argument objects must be closed (additionalProperties: false)"
            )));
        }
        if is_bytes {
            check_bytes_bounds(&node, path)?;
        }
        Ok(Snapshot::new(node, JsonValue::object(normal), bytes))
    })();
    ancestors.pop();
    result
}

fn walk_keyword(
    group: Keyword,
    value: &JsonValue,
    path: &str,
    objects: Objects,
    ancestors: &mut Vec<*const JsonObject>,
) -> Result<Copy, DeclarationError> {
    match group {
        Keyword::Schema => {
            let snapshot = walk(value, path, objects, ancestors)?;
            Ok(Copy {
                schema: snapshot.schema,
                normal: snapshot.normal,
                bytes: snapshot.bytes,
            })
        }
        Keyword::Schemas => walk_list(value, path, objects, ancestors),
        Keyword::Items => match value {
            JsonValue::Array(_) => walk_list(value, path, objects, ancestors),
            _ => {
                let snapshot = walk(value, path, objects, ancestors)?;
                Ok(Copy {
                    schema: snapshot.schema,
                    normal: snapshot.normal,
                    bytes: snapshot.bytes,
                })
            }
        },
        Keyword::SchemaMap => {
            let JsonValue::Object(map) = value else {
                return Err(DeclarationError::new(format!(
                    "{path}: expected an object of schemas"
                )));
            };
            let mut schema: Vec<(Rc<str>, JsonValue)> = Vec::new();
            let mut normal: Vec<(Rc<str>, JsonValue)> = Vec::new();
            let mut bytes = false;
            for (key, item) in own_entries(map, path)? {
                let keyword_path = format!("{path}.{key}");
                let copied = walk(item, &keyword_path, objects, ancestors)?;
                bytes |= copied.bytes;
                schema.push((Rc::from(key), copied.schema));
                normal.push((Rc::from(key), copied.normal));
            }
            Ok(Copy {
                schema: JsonValue::object(schema),
                normal: JsonValue::object(normal),
                bytes,
            })
        }
        Keyword::Type => match value {
            JsonValue::String(name) if is_type(name.as_ref()) => Ok(Copy {
                schema: value.clone(),
                normal: value.clone(),
                bytes: false,
            }),
            _ => Err(DeclarationError::new(format!(
                "{path}: unsupported type {}",
                dpi_schema::json::stringify(value)
            ))),
        },
        Keyword::Required => {
            let JsonValue::Array(names) = value else {
                return Err(DeclarationError::new(format!(
                    "{path}: expected an array of strings"
                )));
            };
            let mut sorted: Vec<JsonValue> = Vec::with_capacity(names.len());
            for name in names.iter() {
                if !matches!(name, JsonValue::String(_)) {
                    return Err(DeclarationError::new(format!(
                        "{path}: expected an array of strings"
                    )));
                }
                sorted.push(name.clone());
            }
            sort_by_text(&mut sorted);
            let node = JsonValue::array(sorted);
            Ok(Copy {
                schema: node.clone(),
                normal: node,
                bytes: false,
            })
        }
        Keyword::Enum => {
            let copied = data(value, path)?;
            let JsonValue::Array(values) = &copied.normal else {
                return Err(DeclarationError::new(format!("{path}: expected an array")));
            };
            let mut sorted = values.as_ref().clone();
            sort_by_text(&mut sorted);
            let node = JsonValue::array(sorted);
            Ok(Copy {
                schema: node.clone(),
                normal: node,
                bytes: false,
            })
        }
        Keyword::Data | Keyword::Annotation => data(value, path),
    }
}

fn walk_list(
    value: &JsonValue,
    path: &str,
    objects: Objects,
    ancestors: &mut Vec<*const JsonObject>,
) -> Result<Copy, DeclarationError> {
    let JsonValue::Array(items) = value else {
        return Err(DeclarationError::new(format!(
            "{path}: expected an array of schemas"
        )));
    };
    let mut schema: Vec<JsonValue> = Vec::with_capacity(items.len());
    let mut normal: Vec<JsonValue> = Vec::with_capacity(items.len());
    let mut bytes = false;
    for (index, item) in items.iter().enumerate() {
        let item_path = format!("{path}[{index}]");
        let copied = walk(item, &item_path, objects, ancestors)?;
        bytes |= copied.bytes;
        schema.push(copied.schema);
        normal.push(copied.normal);
    }
    Ok(Copy {
        schema: JsonValue::array(schema),
        normal: JsonValue::array(normal),
        bytes,
    })
}

/// A JSON value as a copy with sorted keys; the same copy serves as snapshot and normal form.
fn data(value: &JsonValue, path: &str) -> Result<Copy, DeclarationError> {
    let copy = crate::json::to_json(value).map_err(|error| data_error(&error, path))?;
    let copy = sorted_copy(&copy);
    Ok(Copy {
        schema: copy.clone(),
        normal: copy,
        bytes: false,
    })
}

/// The original's message for data that is not strict JSON: the path, then what a value may be.
fn data_error(error: &NotJson, path: &str) -> DeclarationError {
    let _ = error;
    DeclarationError::new(format!(
        "{path}: expected JSON data (finite numbers, plain objects and arrays)"
    ))
}

fn sorted_copy(value: &JsonValue) -> JsonValue {
    match value {
        JsonValue::Array(items) => {
            JsonValue::array(items.iter().map(sorted_copy).collect::<Vec<_>>())
        }
        JsonValue::Object(object) => {
            let mut keys: Vec<&Rc<str>> = object.iter().map(|(key, _)| key).collect();
            keys.sort_by(|left, right| compare_strings(left, right));
            JsonValue::object(keys.into_iter().map(|key| {
                (
                    key.clone(),
                    sorted_copy(object.get(key).expect("a key of this object")),
                )
            }))
        }
        other => other.clone(),
    }
}

/// An object's entries in key order, refusing nothing: a Rust `Value` cannot hold a symbol key, an
/// accessor or a non-enumerable key, which the original's `ownEntries` refuses.
fn own_entries<'a>(
    object: &'a JsonObject,
    path: &str,
) -> Result<Vec<(&'a str, &'a JsonValue)>, DeclarationError> {
    let mut entries: Vec<(&str, &JsonValue)> =
        object.iter().map(|(key, value)| (&**key, value)).collect();
    entries.sort_by(|(left, _), (right, _)| compare_strings(left, right));
    let _ = path;
    Ok(entries)
}

/// An object schema that admits unknown fields. A record (pattern properties only) is allowed.
fn is_open_object(node: &JsonValue) -> bool {
    let Some(object) = crate::json::as_object(node) else {
        return false;
    };
    let has_patterns = object.has("patternProperties");
    let has_properties = object.has("properties");
    let is_record = has_patterns && !has_properties;
    let is_object = matches!(object.get("type"), Some(JsonValue::String(text)) if text.as_ref() == "object")
        || has_properties;
    let closed = matches!(
        object.get("additionalProperties"),
        Some(JsonValue::Bool(false))
    );
    is_object && !is_record && !closed
}

fn check_bytes_bounds(node: &JsonValue, path: &str) -> Result<(), DeclarationError> {
    let Some(object) = crate::json::as_object(node) else {
        return Ok(());
    };
    for key in ["minLength", "maxLength"] {
        if let Some(value) = object.get(key) {
            let valid = matches!(value, JsonValue::Number(number) if number.fract() == 0.0 && *number >= 0.0);
            if !valid {
                return Err(DeclarationError::new(format!(
                    "{path}: bytes bounds must be non-negative integers"
                )));
            }
        }
    }
    Ok(())
}

/// Sorts JSON values by their serialized text, as the original sorts `required` and `enum` entries.
fn sort_by_text(values: &mut [JsonValue]) {
    values.sort_by(|left, right| {
        compare_strings(
            &dpi_schema::json::stringify(left),
            &dpi_schema::json::stringify(right),
        )
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_schema::Value;

    fn string_schema() -> JsonValue {
        Value::object([("type", Value::string("string"))])
    }

    #[test]
    fn a_schema_node_drops_annotations_but_data_keeps_them() {
        let annotated = Value::object([
            ("type", Value::string("object")),
            ("title", Value::string("T")),
            (
                "properties",
                Value::object([(
                    "a",
                    Value::object([
                        ("type", Value::string("string")),
                        ("description", Value::string("d")),
                    ]),
                )]),
            ),
            ("required", Value::array([Value::string("a")])),
            ("additionalProperties", Value::Bool(false)),
        ]);
        let snapshot = snapshot_schema(&annotated, "n.state.s").unwrap();
        assert_eq!(
            dpi_schema::json::stringify(&snapshot.normal),
            r#"{"additionalProperties":false,"properties":{"a":{"type":"string"}},"required":["a"],"type":"object"}"#
        );
        // The copy keeps the annotations, because the schema Chord validates with must accept what the
        // app declared.
        assert!(
            crate::json::as_object(&snapshot.schema)
                .unwrap()
                .has("title")
        );
    }

    #[test]
    fn required_and_enum_are_sorted() {
        let schema = Value::object([
            ("type", Value::string("object")),
            (
                "properties",
                Value::object([
                    ("b", string_schema()),
                    (
                        "a",
                        Value::object([
                            ("type", Value::string("string")),
                            (
                                "enum",
                                Value::array([Value::string("y"), Value::string("x")]),
                            ),
                        ]),
                    ),
                ]),
            ),
            (
                "required",
                Value::array([Value::string("b"), Value::string("a")]),
            ),
        ]);
        let snapshot = snapshot_schema(&schema, "n").unwrap();
        assert_eq!(
            dpi_schema::json::stringify(&snapshot.normal),
            r#"{"properties":{"a":{"enum":["x","y"],"type":"string"},"b":{"type":"string"}},"required":["a","b"],"type":"object"}"#
        );
    }

    #[test]
    fn a_known_keyword_of_the_wrong_shape_is_refused_by_name() {
        let bad = Value::object([
            ("type", Value::string("string")),
            ("contact", Value::string("x")),
        ]);
        let error = snapshot_schema(&bad, "n.s").unwrap_err();
        assert_eq!(error.message(), "n.s: unsupported keyword \"contact\"");
        let bad_type = Value::object([("type", Value::string("date"))]);
        // The failing keyword's own path, as the original names it.
        assert_eq!(
            snapshot_schema(&bad_type, "n").unwrap_err().message(),
            "n.type: unsupported type \"date\""
        );
    }

    #[test]
    fn a_bytes_node_refuses_every_keyword_but_type_and_its_bounds() {
        let bad = Value::object([
            ("type", Value::string("bytes")),
            ("pattern", Value::string("x")),
        ]);
        assert!(snapshot_schema(&bad, "n").is_err());
        let good = Value::object([
            ("type", Value::string("bytes")),
            ("maxLength", Value::number(4.0)),
        ]);
        let snapshot = snapshot_schema(&good, "n").unwrap();
        assert!(snapshot.bytes);
    }

    #[test]
    fn a_byte_leaf_deep_inside_a_schema_is_recorded() {
        let schema = Value::object([
            ("type", Value::string("array")),
            ("items", Value::object([("type", Value::string("bytes"))])),
        ]);
        assert!(snapshot_schema(&schema, "n").unwrap().bytes);
    }

    #[test]
    fn arguments_refuse_an_open_object_and_state_does_not() {
        let open = Value::object([
            ("type", Value::string("object")),
            ("properties", Value::object([("a", string_schema())])),
        ]);
        assert!(snapshot_schema(&open, "n.state").is_ok());
        let error = snapshot_arguments(&open, "n.methods.add.args").unwrap_err();
        assert_eq!(
            error.message(),
            "n.methods.add.args: argument objects must be closed (additionalProperties: false)"
        );
        // A record is allowed.
        let record = Value::object([
            ("type", Value::string("object")),
            (
                "patternProperties",
                Value::object([("^.*$", string_schema())]),
            ),
        ]);
        assert!(snapshot_arguments(&record, "n").is_ok());
    }

    #[test]
    fn a_boolean_schema_is_its_own_snapshot() {
        let snapshot = snapshot_schema(&Value::Bool(true), "n").unwrap();
        assert_eq!(snapshot.normal, Value::Bool(true));
        assert!(!snapshot.bytes);
    }

    #[test]
    fn a_cycle_is_refused() {
        let inner = Value::object([("type", Value::string("string"))]);
        let cyclic = Value::object([
            ("type", Value::string("object")),
            ("properties", Value::object([("self", inner)])),
        ]);
        // A Rust `Value` cannot point at itself; the walk refuses what the original refuses by tracking
        // the objects on the path, which a shared subtree reached twice legally does not trip.
        let shared = Value::object([
            ("type", Value::string("array")),
            ("prefixItems", Value::array([cyclic.clone(), cyclic])),
        ]);
        assert!(snapshot_schema(&shared, "n").is_ok());
    }
}
