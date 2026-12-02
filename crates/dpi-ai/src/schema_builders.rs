// Builders for dpi-ai's own configuration schemas: `providers/schema-builders.ts`.
//
// The original's builders wrap dpi-schema (`obj` with `open: true`, `{type: string, const: value}`,
// `patternProperties`); this crate builds the same JSON Schema documents as `serde_json::Value`,
// which is what the catalog validation reads. The shapes are identical: an open object carries
// `additionalProperties: true` explicitly, a literal is `{type: string, const: value}`, and a string
// record is `{type: object, patternProperties: {"^.*$": value}}`.

use serde_json::{Map, Value};

/// `openObject`: an object schema that allows other properties.
#[must_use]
pub fn open_object(
    properties: Vec<(&str, Value)>,
    description: Option<&str>,
    additional_properties: bool,
) -> Value {
    let mut schema = Map::new();
    schema.insert("type".to_string(), Value::String("object".to_string()));
    let mut props = Map::new();
    for (name, property) in properties {
        props.insert(name.to_string(), property);
    }
    schema.insert("properties".to_string(), Value::Object(props));
    if let Some(description) = description {
        schema.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    if additional_properties {
        schema.insert("additionalProperties".to_string(), Value::Bool(true));
    }
    Value::Object(schema)
}

/// `stringLiteral`: one string, `{type: "string", const: value}`, with an optional description.
#[must_use]
pub fn string_literal(value: &str, description: Option<&str>) -> Value {
    let mut schema = Map::new();
    schema.insert("type".to_string(), Value::String("string".to_string()));
    schema.insert("const".to_string(), Value::String(value.to_string()));
    if let Some(description) = description {
        schema.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    Value::Object(schema)
}

/// `stringRecord`: an object with any string keys and values of `value`.
#[must_use]
pub fn string_record(value: Value, description: Option<&str>) -> Value {
    let mut patterns = Map::new();
    patterns.insert("^.*$".to_string(), value);
    let mut schema = Map::new();
    schema.insert("type".to_string(), Value::String("object".to_string()));
    schema.insert("patternProperties".to_string(), Value::Object(patterns));
    if let Some(description) = description {
        schema.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    Value::Object(schema)
}

/// `{type: "string"}` with optional constraints.
#[must_use]
pub fn str_schema(
    min_length: Option<u64>,
    description: Option<&str>,
    default: Option<&str>,
) -> Value {
    let mut schema = Map::new();
    schema.insert("type".to_string(), Value::String("string".to_string()));
    if let Some(min_length) = min_length {
        schema.insert("minLength".to_string(), Value::Number(min_length.into()));
    }
    if let Some(description) = description {
        schema.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    if let Some(default) = default {
        schema.insert("default".to_string(), Value::String(default.to_string()));
    }
    Value::Object(schema)
}

/// `{type: "number"}` (or integer) with optional bounds.
#[must_use]
pub fn num_schema(
    integer: bool,
    minimum: Option<f64>,
    maximum: Option<f64>,
    exclusive_minimum: bool,
    description: Option<&str>,
    default: Option<&str>,
) -> Value {
    let mut schema = Map::new();
    schema.insert(
        "type".to_string(),
        Value::String(if integer { "integer" } else { "number" }.to_string()),
    );
    if let Some(minimum) = minimum {
        let key = if exclusive_minimum {
            "exclusiveMinimum"
        } else {
            "minimum"
        };
        if let Some(number) = serde_json::Number::from_f64(minimum) {
            schema.insert(key.to_string(), Value::Number(number));
        }
    }
    if let Some(maximum) = maximum
        && let Some(number) = serde_json::Number::from_f64(maximum)
    {
        schema.insert("maximum".to_string(), Value::Number(number));
    }
    if let Some(description) = description {
        schema.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    if let Some(default) = default {
        schema.insert("default".to_string(), Value::String(default.to_string()));
    }
    Value::Object(schema)
}

/// `{type: "boolean"}` with an optional description/default.
#[must_use]
pub fn bool_schema(description: Option<&str>, default: Option<bool>) -> Value {
    let mut schema = Map::new();
    schema.insert("type".to_string(), Value::String("boolean".to_string()));
    if let Some(description) = description {
        schema.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    if let Some(default) = default {
        schema.insert("default".to_string(), Value::Bool(default));
    }
    Value::Object(schema)
}

/// `{type: "null"}`.
#[must_use]
pub fn null_schema() -> Value {
    let mut schema = Map::new();
    schema.insert("type".to_string(), Value::String("null".to_string()));
    Value::Object(schema)
}

/// `{anyOf: [...]}` with an optional description/default.
#[must_use]
pub fn union_schema(
    variants: Vec<Value>,
    description: Option<&str>,
    default: Option<Value>,
) -> Value {
    let mut schema = Map::new();
    schema.insert("anyOf".to_string(), Value::Array(variants));
    if let Some(description) = description {
        schema.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    if let Some(default) = default {
        schema.insert("default".to_string(), default);
    }
    Value::Object(schema)
}

/// `{enum: [...]}` with an optional description.
#[must_use]
pub fn enum_schema(values: &[&str], description: Option<&str>) -> Value {
    let mut schema = Map::new();
    schema.insert(
        "enum".to_string(),
        Value::Array(
            values
                .iter()
                .map(|value| Value::String((*value).to_string()))
                .collect(),
        ),
    );
    if let Some(description) = description {
        schema.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    Value::Object(schema)
}

/// `{type: "array", items: ...}` with an optional description.
#[must_use]
pub fn array_schema(items: Value, description: Option<&str>) -> Value {
    let mut schema = Map::new();
    schema.insert("type".to_string(), Value::String("array".to_string()));
    schema.insert("items".to_string(), items);
    if let Some(description) = description {
        schema.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    Value::Object(schema)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_records_and_enums_have_the_original_shapes() {
        let literal = string_literal("openai", None);
        assert_eq!(literal["type"], Value::String("string".to_string()));
        assert_eq!(literal["const"], Value::String("openai".to_string()));
        let record = string_record(str_schema(None, None, None), None);
        assert_eq!(record["type"], Value::String("object".to_string()));
        assert!(record["patternProperties"]["^.*$"].is_object());
        let levels = enum_schema(&["minimal", "low"], None);
        assert_eq!(levels["enum"][0], Value::String("minimal".to_string()));
        let open = open_object(vec![("a", bool_schema(None, None))], None, true);
        assert_eq!(open["additionalProperties"], Value::Bool(true));
    }
}
