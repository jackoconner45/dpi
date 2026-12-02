// An MCP tool's input schema in the shape LLM tool APIs accept, from `input-schema.ts`.
//
// Tool parameters must be objects, MCP servers may omit `type`, and some providers reject object
// schemas without `properties`. Other keywords are kept, and so is their order, because the schema
// is sent to a provider as written.

use serde_json::{Map, Value};

/// The tool's input schema as an object schema: `type` defaults to `"object"` and `properties` to
/// `{}`, everything else is kept as it was.
pub fn normalize_mcp_input_schema(schema: &Map<String, Value>) -> Map<String, Value> {
    let mut normalized = schema.clone();
    normalized
        .entry("type")
        .or_insert_with(|| Value::String("object".into()));
    normalized
        .entry("properties")
        .or_insert_with(|| Value::Object(Map::new()));
    normalized
}

/// [`normalize_mcp_input_schema`] over a JSON value, for a schema a caller still holds as JSON.
pub fn normalize_mcp_input_schema_value(schema: &Value) -> Map<String, Value> {
    match schema.as_object() {
        Some(object) => normalize_mcp_input_schema(object),
        // `{ ...schema }` of a non-object spreads nothing, so the result is just the defaults.
        None => normalize_mcp_input_schema(&Map::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_type_and_properties_are_filled_in() {
        assert_eq!(
            Value::Object(normalize_mcp_input_schema_value(&serde_json::json!({}))),
            serde_json::json!({"type": "object", "properties": {}})
        );
        assert_eq!(
            Value::Object(normalize_mcp_input_schema_value(
                &serde_json::json!({"type": "object"})
            )),
            serde_json::json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn own_keywords_are_kept_in_order() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"query": {"type": "string"}},
            "required": ["query"],
            "additionalProperties": false,
        });
        assert_eq!(
            Value::Object(normalize_mcp_input_schema_value(&schema)),
            schema
        );
        assert_eq!(
            Value::Object(normalize_mcp_input_schema_value(
                &serde_json::json!({"properties": {"a": {}}, "$defs": {"x": {}}})
            )),
            serde_json::json!({"properties": {"a": {}}, "$defs": {"x": {}}, "type": "object"})
        );
    }
}
