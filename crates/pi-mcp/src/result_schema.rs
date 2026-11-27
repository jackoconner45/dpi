// The output schema of an MCP tool for programs that call it, ported from `result-schema.ts`.
//
// A program (a code-mode script, say) receives the whole `CallToolResult`, so the tool's own output
// schema becomes the `structuredContent` subschema. That move breaks the tool's local JSON
// references: `#/$defs/Hit` would now resolve against the outer document. `relocate_schema`
// rewrites them to point below the new location, so they resolve to the same subschemas as before.

use serde_json::{Map, Value};

/// MCP content blocks as one compact type with the fields of text and image blocks, which scripts
/// read most. Rendered into every MCP tool's declaration.
fn content_block_schema() -> Value {
    let mut properties = Map::new();
    properties.insert(
        "type".into(),
        serde_json::json!({"enum": ["text", "image", "audio", "resource_link", "resource"]}),
    );
    properties.insert("text".into(), serde_json::json!({"type": "string"}));
    properties.insert("data".into(), serde_json::json!({"type": "string"}));
    properties.insert("mimeType".into(), serde_json::json!({"type": "string"}));
    let mut schema = Map::new();
    schema.insert("type".into(), "object".into());
    schema.insert("properties".into(), Value::Object(properties));
    schema.insert("required".into(), serde_json::json!(["type"]));
    schema.insert("additionalProperties".into(), Value::Bool(true));
    Value::Object(schema)
}

/// Output schema of an MCP tool: the `CallToolResult` programs receive (without `_meta`, which
/// callers drop), with the tool's own output schema as `structuredContent`. Without one, structured
/// content may be any JSON value, which is the empty schema `{}`.
pub fn create_mcp_result_schema(structured_content_schema: Option<&Value>) -> Map<String, Value> {
    let mut properties = Map::new();
    let mut content = Map::new();
    content.insert("type".into(), "array".into());
    content.insert("items".into(), content_block_schema());
    properties.insert("content".into(), Value::Object(content));
    properties.insert(
        "structuredContent".into(),
        match structured_content_schema {
            Some(schema) => relocate_schema(schema, "#/properties/structuredContent"),
            None => Value::Object(Map::new()),
        },
    );
    let mut is_error = Map::new();
    is_error.insert("type".into(), "boolean".into());
    properties.insert("isError".into(), Value::Object(is_error));

    let mut schema = Map::new();
    schema.insert("type".into(), "object".into());
    schema.insert("properties".into(), Value::Object(properties));
    schema.insert("required".into(), serde_json::json!(["content"]));
    // Fields newer protocol versions add.
    schema.insert("additionalProperties".into(), Value::Bool(true));
    schema
}

/// Keywords whose values are data, so a `$ref` key in them is not a reference.
const SCHEMA_DATA_KEYWORDS: [&str; 4] = ["const", "enum", "default", "examples"];

/// Keywords whose values map names to schemas, so their keys are names, not keywords.
const SCHEMA_MAP_KEYWORDS: [&str; 6] = [
    "properties",
    "patternProperties",
    "dependentSchemas",
    "dependencies",
    "$defs",
    "definitions",
];

/// `schema` as a subschema at the JSON pointer `pointer` (`#/properties/structuredContent`) of
/// another schema: its local references (`#`, `#/$defs/Item`) are rewritten to point below
/// `pointer`, so they resolve to the same subschemas as before.
pub fn relocate_schema(schema: &Value, pointer: &str) -> Value {
    match schema {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| relocate_schema(item, pointer))
                .collect(),
        ),
        Value::Object(object) => {
            let mut relocated = Map::new();
            for (key, value) in object {
                let replacement = if key == "$ref" {
                    match value.as_str() {
                        Some(reference) if reference == "#" || reference.starts_with("#/") => {
                            // `pointer + value.slice(1)`: `#` becomes the pointer itself.
                            Value::String(format!("{pointer}{}", &reference[1..]))
                        }
                        _ => relocate_schema(value, pointer),
                    }
                } else if SCHEMA_DATA_KEYWORDS.contains(&key.as_str()) {
                    value.clone()
                } else if SCHEMA_MAP_KEYWORDS.contains(&key.as_str()) {
                    match value {
                        Value::Object(map) => Value::Object(
                            map.iter()
                                .map(|(name, subschema)| {
                                    (name.clone(), relocate_schema(subschema, pointer))
                                })
                                .collect(),
                        ),
                        _ => relocate_schema(value, pointer),
                    }
                } else {
                    relocate_schema(value, pointer)
                };
                relocated.insert(key.clone(), replacement);
            }
            Value::Object(relocated)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_an_output_schema_structured_content_is_any_value() {
        let schema = create_mcp_result_schema(None);
        let properties = schema["properties"].as_object().expect("properties");
        // `serde_json::Map` sorts its keys in this workspace, so declaration order is checked where
        // it matters - the wire bytes - and set membership here.
        assert_eq!(
            properties
                .keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            ["content", "structuredContent", "isError"]
                .into_iter()
                .collect()
        );
        assert_eq!(properties["structuredContent"], serde_json::json!({}));
        assert_eq!(schema["required"], serde_json::json!(["content"]));
        assert_eq!(schema["additionalProperties"], Value::Bool(true));
    }

    #[test]
    fn local_references_move_below_structured_content() {
        let output = serde_json::json!({
            "type": "object",
            "properties": {
                "hits": { "type": "array", "items": { "$ref": "#/$defs/Hit" } },
                "children": { "type": "array", "items": { "$ref": "#" } },
                "default": { "$ref": "#/definitions/Hit" },
                "remote": { "$ref": "https://example.com/schema.json" },
            },
            "$defs": { "Hit": { "type": "object", "default": { "$ref": "#/stays" } } },
            "definitions": { "Hit": { "type": "object" } },
        });
        let schema = create_mcp_result_schema(Some(&output));
        let moved = &schema["properties"]["structuredContent"];
        let at = "#/properties/structuredContent";
        assert_eq!(
            moved["properties"]["hits"]["items"]["$ref"],
            Value::String(format!("{at}/$defs/Hit"))
        );
        assert_eq!(
            moved["properties"]["children"]["items"]["$ref"],
            Value::String(at.into())
        );
        assert_eq!(
            moved["properties"]["default"]["$ref"],
            Value::String(format!("{at}/definitions/Hit"))
        );
        assert_eq!(
            moved["properties"]["remote"]["$ref"],
            Value::String("https://example.com/schema.json".into())
        );
        // `default` inside a schema is data, so its `$ref` stays as written.
        assert_eq!(
            moved["$defs"]["Hit"]["default"]["$ref"],
            Value::String("#/stays".into())
        );
    }
}
