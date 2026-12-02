// Params declarations: the policy for params fields and the closed object schema checked on every get.
//
// Design §5, "Params": a flat record of required fields, each a `str()`, `int()`, `bool()` or
// `oneOf(...)` of string literals; constraints allowed, no defaults, optional, nested or unknown
// fields. The check is one compiled closed-object schema, built here once per contract.
//
// The field order is the identity order: the key joins the field values in the order declared, so two
// declarations that differ only in field order are different contracts, and the fingerprint is
// different (the test in `fingerprint.rs` pins that).

use std::rc::Rc;

use dpi_schema::Value as JsonValue;

use crate::contracts::DeclarationError;
use crate::contracts::schema::Schema;
use crate::contracts::snapshot::{Snapshot, snapshot_schema};
use crate::data::validator::ValidatorCache;

/// The schema value of a params field. Params take `str()`, `int()`, `bool()` and `oneOf(...)` of
/// strings, and this is the snapshot that proved it.
pub struct ParamField {
    /// The field's name, as identity order and the schema use it.
    pub name: String,
    /// The field's snapshot: its schema and normal form.
    pub snapshot: Snapshot,
}

/// Declared params: the fields in identity order, the closed object schema of all of them, and its
/// normal form.
///
/// Cloning shares nothing but the schema tree, which is immutable; the compiled validator is not carried, since
/// a copy is used to declare a new contract's params.
pub struct ParamsData {
    /// Field names in identity order.
    pub fields: Vec<String>,
    /// The closed object schema of all fields.
    pub schema: Snapshot,
    /// `[field, normal form]` pairs in identity order: the params part of the fingerprint.
    pub normal: JsonValue,
    /// The validator of `schema`, compiled on first use.
    validator: ValidatorCache,
}

impl ParamsData {
    /// Reads declared params fields: each a required `str()`, `int()`, `bool()` or `oneOf(...)` of
    /// strings, constraints allowed, no default.
    ///
    /// `declared` keeps declaration order, which is identity order.
    pub fn read(
        declared: Vec<(String, Schema)>,
        path: &str,
    ) -> Result<ParamsData, DeclarationError> {
        let mut fields = Vec::with_capacity(declared.len());
        let mut snapshots = Vec::with_capacity(declared.len());
        for (field, schema) in declared {
            let field_path = format!("{path}.{field}");
            let refused = || {
                DeclarationError::new(format!(
                    "{field_path}: a param is a required str(), int(), bool() or oneOf(...) of strings"
                ))
            };
            if schema.is_optional() {
                return Err(refused());
            }
            let snapshot = snapshot_schema(&schema.value(), &field_path)?;
            if !is_param_schema(&snapshot.normal) {
                return Err(refused());
            }
            fields.push(field);
            snapshots.push(snapshot);
        }
        let properties: Vec<(Rc<str>, JsonValue)> = snapshots
            .iter()
            .zip(fields.iter())
            .map(|(snapshot, field)| (Rc::from(field.as_str()), snapshot.schema.clone()))
            .collect();
        let schema = Snapshot::new(
            JsonValue::object([
                (Rc::from("type"), JsonValue::string("object")),
                (Rc::from("properties"), JsonValue::object(properties)),
                (
                    Rc::from("required"),
                    JsonValue::array(fields.iter().map(|field| JsonValue::string(field.as_str()))),
                ),
                (Rc::from("additionalProperties"), JsonValue::Bool(false)),
            ]),
            JsonValue::Null,
            false,
        );
        // The schema's own normal form is not what a contract's fingerprint carries: params carry the
        // `[field, normal]` pairs, in identity order.
        let normal = JsonValue::array(
            fields
                .iter()
                .zip(snapshots.iter())
                .map(|(field, snapshot)| {
                    JsonValue::array([JsonValue::string(field.as_str()), snapshot.normal.clone()])
                })
                .collect::<Vec<_>>(),
        );
        Ok(ParamsData {
            fields,
            schema,
            normal,
            validator: ValidatorCache::new(),
        })
    }

    /// Empty params: no fields, the closed empty object.
    pub fn empty() -> ParamsData {
        ParamsData::read(Vec::new(), "params").expect("an empty params record is valid")
    }

    /// The validator of the closed object, compiled on first use.
    pub fn validator(&self, context: &crate::context::Context) -> Rc<dpi_schema::Validator> {
        self.validator.get(&self.schema_json(), context)
    }

    fn schema_json(&self) -> dpi_schema::JsonSchema {
        dpi_schema::JsonSchema::from_value(self.schema.schema.clone())
    }

    /// The params' normal form: the `[field, normal]` pairs in identity order.
    pub fn normal(&self) -> &JsonValue {
        &self.normal
    }
}

impl Clone for ParamsData {
    fn clone(&self) -> ParamsData {
        ParamsData {
            fields: self.fields.clone(),
            schema: self.schema.clone(),
            normal: self.normal.clone(),
            validator: ValidatorCache::new(),
        }
    }
}

impl std::fmt::Debug for ParamsData {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ParamsData")
            .field("fields", &self.fields)
            .finish_non_exhaustive()
    }
}

/// Whether a params field's normal form is one a param takes: a scalar with the allowed keywords, or a
/// `oneOf(...)` of string literals.
fn is_param_schema(normal: &JsonValue) -> bool {
    let Some(node) = crate::json::as_object(normal) else {
        return false;
    };
    if let Some(branches) = node.get("anyOf") {
        return node.len() == 1 && branches.items().iter().all(is_string_literal);
    }
    let Some(JsonValue::String(text)) = node.get("type") else {
        return false;
    };
    let allowed: &[&str] = match text.as_ref() {
        "string" => &["type", "minLength", "maxLength", "pattern", "format"],
        "integer" => &[
            "type",
            "minimum",
            "maximum",
            "exclusiveMinimum",
            "exclusiveMaximum",
            "multipleOf",
        ],
        "boolean" => &["type"],
        _ => return false,
    };
    node.iter().all(|(key, _)| allowed.contains(&key.as_ref()))
}

/// A `oneOf(...)` branch: `{ type: "string", const: <string> }` and nothing else.
fn is_string_literal(branch: &JsonValue) -> bool {
    let Some(node) = crate::json::as_object(branch) else {
        return false;
    };
    node.len() == 2
        && matches!(node.get("type"), Some(JsonValue::String(text)) if text.as_ref() == "string")
        && matches!(node.get("const"), Some(JsonValue::String(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::schema::{int, one_of, str};

    fn field(name: &str, schema: Schema) -> (String, Schema) {
        (name.to_string(), schema)
    }

    #[test]
    fn a_params_record_is_a_closed_object_in_declaration_order() {
        let params = ParamsData::read(
            vec![field("session", str()), field("count", int())],
            "notes.params",
        )
        .unwrap();
        assert_eq!(params.fields, vec!["session", "count"]);
        assert_eq!(
            dpi_schema::json::stringify(&params.schema.schema),
            r#"{"type":"object","properties":{"session":{"type":"string"},"count":{"type":"integer"}},"required":["session","count"],"additionalProperties":false}"#
        );
        assert_eq!(
            dpi_schema::json::stringify(&params.normal),
            r#"[["session",{"type":"string"}],["count",{"type":"integer"}]]"#
        );
    }

    #[test]
    fn a_literal_union_is_a_param() {
        let params = ParamsData::read(
            vec![field("mode", one_of(["read", "write"]))],
            "notes.params",
        )
        .unwrap();
        assert_eq!(params.fields, vec!["mode"]);
    }

    #[test]
    fn a_nested_array_an_object_and_a_default_are_refused() {
        let nested = Schema::from_value(JsonValue::object([("type", JsonValue::string("array"))]));
        assert!(ParamsData::read(vec![field("a", nested)], "n.params").is_err());
        let object = Schema::from_value(JsonValue::object([
            ("type", JsonValue::string("object")),
            (
                "properties",
                JsonValue::object(Vec::<(Rc<str>, JsonValue)>::new()),
            ),
            ("additionalProperties", JsonValue::Bool(false)),
        ]));
        assert!(ParamsData::read(vec![field("a", object)], "n.params").is_err());
        let with_default = Schema::from_value(JsonValue::object([
            ("type", JsonValue::string("string")),
            ("default", JsonValue::string("x")),
        ]));
        assert!(ParamsData::read(vec![field("a", with_default)], "n.params").is_err());
    }

    #[test]
    fn a_number_that_is_not_an_integer_is_refused() {
        let number = Schema::from_value(JsonValue::object([("type", JsonValue::string("number"))]));
        assert!(ParamsData::read(vec![field("a", number)], "n.params").is_err());
    }

    #[test]
    fn the_error_names_the_field_and_the_policy() {
        let number = Schema::from_value(JsonValue::object([("type", JsonValue::string("number"))]));
        let error = ParamsData::read(vec![field("amount", number)], "notes.params").unwrap_err();
        assert_eq!(
            error.message(),
            "notes.params.amount: a param is a required str(), int(), bool() or oneOf(...) of strings"
        );
    }
}
