// A JSON Schema as a value: `true`, `false`, or an object read keyword by keyword.

use std::rc::Rc;

use crate::value::{Object, Value};

/// A JSON Schema: `true` (accepts everything), `false` (accepts nothing) or an object.
///
/// Schemas come from tool definitions, MCP servers and other untrusted sources, so every keyword is
/// read defensively at the point it is used - a `required` that is not an array of strings, a
/// `minimum` that is not a number, a `properties` that is not an object. That is the original's stance
/// (`compile()` reads every keyword without trusting a static shape) and it is what lets a malformed
/// schema reject values instead of panicking the process.
///
/// The wrapper exists so a schema cannot be confused with the value it validates: both are [`Value`]
/// at heart, and a `$ref` to `#/properties/a` has to walk one as a document.
#[derive(Clone, Debug)]
pub enum JsonSchema {
    /// `true`: every value is valid.
    True,
    /// `false`: no value is valid.
    False,
    /// A schema object, read keyword by keyword.
    Object(Rc<Object>),
    /// A node that is neither a boolean nor an object. The original throws while compiling one; this
    /// carries the value so [`compile`](crate::compile) can report it in the same words.
    NotASchema(Value),
}

impl JsonSchema {
    /// Wraps a value as a schema, for a document read from JSON.
    pub fn from_value(value: Value) -> JsonSchema {
        match value {
            Value::Bool(true) => JsonSchema::True,
            Value::Bool(false) => JsonSchema::False,
            Value::Object(object) => JsonSchema::Object(object),
            other => JsonSchema::NotASchema(other),
        }
    }

    /// The schema as a [`Value`], for a resolver walking a document.
    pub fn as_value(&self) -> Value {
        match self {
            JsonSchema::True => Value::Bool(true),
            JsonSchema::False => Value::Bool(false),
            JsonSchema::Object(object) => Value::Object(Rc::clone(object)),
            JsonSchema::NotASchema(value) => value.clone(),
        }
    }

    /// The schema object, or `None` for a boolean schema or a non-schema node.
    pub fn object(&self) -> Option<&Rc<Object>> {
        match self {
            JsonSchema::Object(object) => Some(object),
            _ => None,
        }
    }

    /// A keyword of the schema object; `None` for a boolean schema or an absent keyword.
    pub fn get(&self, keyword: &str) -> Option<&Value> {
        self.object().and_then(|object| object.get(keyword))
    }

    /// Whether the schema has the keyword at all (`Object.hasOwn`), which a `const: null` needs.
    pub fn has(&self, keyword: &str) -> bool {
        self.object().is_some_and(|object| object.has(keyword))
    }

    /// The schema with `keywords` replacing its own, for the annotating build that splits a node into
    /// its plain part and its annotating parts.
    pub fn without(&self, keywords: &[(Rc<str>, Value)]) -> JsonSchema {
        let mut object = Object::default();
        for (key, value) in keywords {
            object.insert(Rc::clone(key), value.clone());
        }
        JsonSchema::Object(Rc::new(object))
    }

    /// The keywords of the schema object, in property order.
    pub fn keywords(&self) -> impl Iterator<Item = (&Rc<str>, &Value)> {
        self.object()
            .map(|object| object.iter())
            .into_iter()
            .flatten()
            .map(|(key, value)| (key, value))
    }
}

impl From<Value> for JsonSchema {
    fn from(value: Value) -> JsonSchema {
        JsonSchema::from_value(value)
    }
}

impl From<&Value> for JsonSchema {
    fn from(value: &Value) -> JsonSchema {
        JsonSchema::from_value(value.clone())
    }
}

/// Raised when a schema cannot be compiled: a node that is not a schema, or a `$ref` naming nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompileError {
    /// A node that is neither an object nor a boolean, with its JSON text as the original prints it.
    NotASchema(String),
    /// A `$ref` that names nothing, with the reference as written.
    UnresolvedRef(String),
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompileError::NotASchema(text) => {
                write!(
                    formatter,
                    "A schema must be an object or a boolean, got {text}"
                )
            }
            CompileError::UnresolvedRef(reference) => {
                write!(formatter, "Unresolved $ref {reference}")
            }
        }
    }
}

impl std::error::Error for CompileError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_boolean_and_object_schemas() {
        assert!(JsonSchema::True.get("type").is_none());
        let schema = JsonSchema::from(crate::json::parse(r#"{"const":null}"#).unwrap());
        assert!(schema.has("const"));
        assert_eq!(schema.get("const"), Some(&Value::Null));
    }

    #[test]
    fn keeps_a_non_schema_node_for_the_error_message() {
        let schema = JsonSchema::from(Value::Number(1.0));
        assert!(matches!(schema, JsonSchema::NotASchema(Value::Number(_))));
    }
}
