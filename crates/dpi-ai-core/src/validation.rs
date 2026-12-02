// Validating a tool call's arguments against its schema, and the error the model reads.
//
// `utils/validation.ts`. The rules that matter are:
//
//   * The arguments are **coerced first**: models send `"42"` for a number, a single value where an
//     array was declared, and `null` for an omitted optional property, and `dpi-schema`'s `parse()`
//     repairs all three. So the value handed to a tool is not the value the model sent.
//   * A `ToolCall.argumentsError` short-circuits validation: the model's argument text was not a
//     JSON object at all, and the tool gets that description instead of a schema complaint.
//   * The error text is the tool result the model re-reads, so it is reproduced byte for byte: a
//     header naming the tool, one `  - <path>: <message>` line per failure, then the received
//     arguments as `JSON.stringify(arguments, null, 2)`.
//
// The paths are `dpi-schema`'s JSON Pointers rewritten into the dotted form a model relates to
// (`/edits/0/oldText` becomes `edits.0.oldText`), and the root is spelled `root` rather than `""`.
//
// ## The validator cache
//
// The original caches one compiled validator per schema object in a `WeakMap`, keyed by the schema's
// identity, so a long-lived tool is compiled once. Rust's equivalent key is the schema value, and
// this port does not cache at all: [`Tool::parameters`] is an owned [`JsonObject`] with no stable
// identity to key a `WeakMap` on, and a cache keyed by schema *content* would cost a deep comparison
// on every call - more than the compile it saves for the one-argument-per-call case this is used
// in. A caller that validates the same schema many times should hold a
// [`CoercingValidator`](dpi_schema::CoercingValidator) itself; [`compile_tool_validator`] and
// [`validate_with`] exist for exactly that.

use std::rc::Rc;

use dpi_schema::{
    CoercingValidator, CompileOptions, Formats, ParseResult, UnresolvedRefs, Value,
    compile_coercing,
};

use crate::content::ToolCall;
use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue};
use crate::tool::Tool;

/// Compiles a tool's argument schema, with the options `utils/validation.ts` uses.
///
/// `coerce: true` is the repair models need, and `unresolved_refs: reject` is deliberate: a `$ref`
/// that names nothing - a dangling definition in an MCP server's schema - rejects only the values at
/// its place instead of making every call of the tool fail to compile.
pub fn compile_tool_validator(parameters: &JsonObject) -> Result<CoercingValidator> {
    let schema =
        dpi_schema::JsonSchema::from_value(json_to_value(&JsonValue::Object(parameters.clone())));
    let options = CompileOptions::default()
        .formats(Rc::new(Formats::all().clone()))
        .coerce(true)
        .unresolved_refs(UnresolvedRefs::Reject);
    compile_coercing(schema, &options).map_err(|error| Error::ToolArguments(error.to_string()))
}

/// `validateToolCall`: finds a tool by name and validates the call against it.
///
/// The not-found message is the original's, because it reaches the model the same way a validation
/// failure does.
pub fn validate_tool_call(tools: &[Tool], tool_call: &ToolCall) -> Result<JsonValue> {
    let tool = tools
        .iter()
        .find(|tool| tool.name == tool_call.name)
        .ok_or_else(|| Error::ToolArguments(format!("Tool \"{}\" not found", tool_call.name)))?;
    validate_tool_arguments(tool, tool_call)
}

/// `validateToolArguments`: coerces and validates a tool call's arguments against the tool's schema.
///
/// Returns the validated, coerced arguments as [`JsonValue`], because the original returns `any`:
/// a tool's schema may declare a root that is not an object, and the value is passed to the tool
/// unchanged. The arguments are a copy, so a tool that modifies them never modifies the tool call in
/// the transcript.
pub fn validate_tool_arguments(tool: &Tool, tool_call: &ToolCall) -> Result<JsonValue> {
    let validator = compile_tool_validator(&tool.parameters)?;
    validate_with(&validator, &tool.name, tool_call)
}

/// Validates a tool call against an already-compiled validator.
///
/// The cache-free path for a caller that validates many calls of one tool.
pub fn validate_with(
    validator: &CoercingValidator,
    tool_name: &str,
    tool_call: &ToolCall,
) -> Result<JsonValue> {
    if let Some(arguments_error) = &tool_call.arguments_error {
        return Err(Error::ToolArguments(format!(
            "Invalid arguments for tool \"{tool_name}\": {arguments_error}"
        )));
    }
    let arguments = json_to_value(&JsonValue::Object(tool_call.arguments.clone()));
    match validator.parse(&arguments) {
        ParseResult::Ok(value) => Ok(value_to_json(&value)),
        ParseResult::Err(errors) => Err(Error::ToolArguments(validation_failure(
            tool_name, &arguments, &errors,
        ))),
    }
}

/// The error text for a value that failed validation.
fn validation_failure(
    tool_name: &str,
    arguments: &Value,
    errors: &[dpi_schema::ValidationError],
) -> String {
    let lines: Vec<String> = errors
        .iter()
        .map(|error| {
            format!(
                "  - {}: {}",
                format_validation_path(&error.path),
                error.message
            )
        })
        .collect();
    format!(
        "Validation failed for tool \"{tool_name}\":\n{}\n\nReceived arguments:\n{}",
        lines.join("\n"),
        crate::json_pretty::to_json_pretty_text(&value_to_json(arguments))
    )
}

/// A `dpi-schema` error path (a JSON Pointer) as the dotted path the model sees:
/// `/edits/0/oldText` becomes `edits.0.oldText`, and the root is `root`.
#[must_use]
pub fn format_validation_path(pointer: &str) -> String {
    if pointer.is_empty() {
        return "root".to_string();
    }
    // `~1` is `/` and `~0` is `~`; the order matters, as unescaping `~1` first would turn a literal
    // `~1` escape into a separator.
    pointer[1..]
        .split('/')
        .map(|segment| segment.replace("~1", "/").replace("~0", "~"))
        .collect::<Vec<String>>()
        .join(".")
}

/// Converts a crate [`JsonValue`] into a `dpi-schema` [`Value`].
///
/// Numbers go through `f64`, which is what both sides hold. `JsonValue` cannot carry `undefined`,
/// `bigint` or bytes, so nothing else is needed: a value parsed from JSON is never one of them.
fn json_to_value(value: &JsonValue) -> Value {
    match value {
        JsonValue::Null => Value::Null,
        JsonValue::Bool(flag) => Value::Bool(*flag),
        JsonValue::Number(number) => Value::Number(number.get()),
        JsonValue::String(text) => Value::String(Rc::from(text.as_str())),
        JsonValue::Array(items) => Value::Array(Rc::new(items.iter().map(json_to_value).collect())),
        JsonValue::Object(object) => {
            let mut converted = dpi_schema::Object::default();
            for (key, value) in object.iter() {
                converted.insert(Rc::from(key), json_to_value(value));
            }
            Value::Object(Rc::new(converted))
        }
    }
}

/// Converts a `dpi-schema` [`Value`] back into a crate [`JsonValue`].
///
/// The coercion passes produce only JSON values for JSON input, so the three non-JSON kinds map to
/// their nearest JSON form the way `JSON.stringify` writes them.
fn value_to_json(value: &Value) -> JsonValue {
    match value {
        Value::Null => JsonValue::Null,
        Value::Undefined => JsonValue::Null,
        Value::Bool(flag) => JsonValue::Bool(*flag),
        Value::Number(number) => JsonValue::Number(crate::JsNumber::new(*number)),
        Value::String(text) => JsonValue::String(text.to_string()),
        Value::BigInt(bigint) => JsonValue::String(bigint.to_string()),
        Value::Bytes(bytes) => JsonValue::Array(
            bytes
                .iter()
                .map(|byte| JsonValue::Number(crate::JsNumber::from(u64::from(*byte))))
                .collect(),
        ),
        Value::Array(items) => JsonValue::Array(items.iter().map(value_to_json).collect()),
        Value::Object(object) => JsonValue::Object(
            object
                .iter()
                .map(|(key, value)| (key.to_string(), value_to_json(value)))
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, parameters: JsonObject) -> Tool {
        Tool::new(name, "d", parameters)
    }

    fn object_schema() -> JsonObject {
        let mut path = JsonObject::new();
        path.insert("type", "string");
        let mut properties = JsonObject::new();
        properties.insert("path", JsonValue::Object(path));
        JsonObject::from_iter([
            ("type", JsonValue::from("object")),
            ("properties", JsonValue::Object(properties)),
            ("required", JsonValue::from(vec![JsonValue::from("path")])),
            ("additionalProperties", JsonValue::from(false)),
        ])
    }

    fn call(name: &str, arguments: JsonObject) -> ToolCall {
        ToolCall {
            kind: crate::content::ToolCallKind::ToolCall,
            id: "c1".to_string(),
            name: name.to_string(),
            arguments,
            thought_signature: None,
            namespace: None,
            arguments_error: None,
            extra: crate::Extra::new(),
        }
    }

    #[test]
    fn a_pointer_becomes_a_dotted_path() {
        assert_eq!(format_validation_path(""), "root");
        assert_eq!(
            format_validation_path("/edits/0/oldText"),
            "edits.0.oldText"
        );
        // The unescapes are applied to each segment before the segments are joined, so a `/` that
        // came from `~1` is not also a separator: the path is `a/b` then `c~d`, joined by `.`.
        assert_eq!(format_validation_path("/a~1b/c~0d"), "a/b.c~d");
    }

    #[test]
    fn valid_arguments_come_back_coerced() {
        let tool = tool("read", object_schema());
        let arguments = JsonObject::from_iter([("path", JsonValue::from("a.rs"))]);
        let validated = validate_tool_arguments(&tool, &call("read", arguments)).expect("valid");
        assert_eq!(validated.get("path"), Some(&JsonValue::from("a.rs")));
    }

    #[test]
    fn a_missing_member_is_reported_at_its_own_path() {
        let tool = tool("read", object_schema());
        let error = validate_tool_arguments(&tool, &call("read", JsonObject::new()))
            .expect_err("a missing member");
        let message = error.to_string();
        assert!(
            message.starts_with("Validation failed for tool \"read\":\n  - path: "),
            "{message}"
        );
        assert!(message.ends_with("Received arguments:\n{}"), "{message}");
    }

    #[test]
    fn an_arguments_error_short_circuits() {
        let tool = tool("read", object_schema());
        let mut tool_call = call("read", JsonObject::new());
        tool_call.arguments_error = Some("Expected an object, got \"nope\"".to_string());
        assert_eq!(
            validate_tool_arguments(&tool, &tool_call)
                .unwrap_err()
                .to_string(),
            "Invalid arguments for tool \"read\": Expected an object, got \"nope\""
        );
    }

    #[test]
    fn an_unknown_tool_names_itself() {
        let error = validate_tool_call(&[], &call("nope", JsonObject::new())).unwrap_err();
        assert_eq!(error.to_string(), "Tool \"nope\" not found");
    }
}
