// Turning a tool's JSON Schema into the shape a provider's strict mode requires.
//
// `api/constrained-sampling.ts` decides whether a tool is sent in strict mode and, when it is, rewrites
// its schema into the subset OpenAI-style strict modes accept. The rewrite is the interesting part:
//
//   * Every property becomes required, and an optional property is widened to
//     `anyOf: [schema, { type: "null" }]` rather than being left out of `required`.
//   * `additionalProperties` becomes `false`.
//   * A keyword the strict mode rejects (`$ref`, `oneOf`, `allOf`, `not`, `if`, …) fails the rewrite,
//     which is what makes `strict: "prefer"` fall back to a non-strict tool instead of a rejected
//     request.
//
// ## Why a failure is a value, not an error
//
// `resolveJsonSchemaStrictSampling` has three outcomes and they are not "ok" and "failed": strict, not
// strict (the schema cannot be made strict but the tool accepts that), and a hard failure the caller
// must report (the tool *requires* strict mode and it is unavailable). [`StrictDecision`] is that
// three-way result, so a caller cannot mistake a fallback for a success.
//
// ## The grammar tools
//
// The same file also handles grammar-constrained tools: the provider sends a Lark or regex grammar and
// the arguments arrive as one string property. Only tool *selection* lives here; the streaming
// assembly of that string lives in [`dpi_ai_core::streaming_json`]'s callers and is not needed by the
// providers in this crate yet.

use std::collections::HashMap;

use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::tool::{ConstrainedSampling, ConstrainedSamplingConfig, SchemaStrictness, Tool};

/// Keywords a strict mode rejects outright.
const UNSUPPORTED_STRICT_KEYS: &[&str] = &[
    "$ref",
    "$defs",
    "definitions",
    "allOf",
    "oneOf",
    "patternProperties",
    "dependentSchemas",
    "dependencies",
    "unevaluatedProperties",
    "propertyNames",
    "contains",
    "prefixItems",
    "not",
    "if",
    "then",
    "else",
];

/// Why a schema cannot be made strict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsupportedStrictSchema(String);

impl UnsupportedStrictSchema {
    /// The reason, which the original appends to its own message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for UnsupportedStrictSchema {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// What to do with a tool's constrained-sampling config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrictDecision {
    /// Send the schema rewritten for strict mode.
    Strict,
    /// Send the schema as it is.
    NotStrict,
    /// The tool requires strict mode and the schema (or the provider) cannot provide it.
    Impossible,
}

/// A per-provider veto on a schema keyword the provider's strict mode cannot take.
///
/// The original's `UnsupportedStrictSchemaKeywordCheck`: called with each key and value of a schema
/// node, in property order, and `true` means the node is unsupported. Anthropic uses it for the
/// numeric and string-format keywords its strict tool use rejects.
pub type UnsupportedStrictSchemaKeywordCheck<'a> = &'a dyn Fn(&str, &JsonValue) -> bool;

/// `resolveJsonSchemaStrictSampling`: decide, and report the schema that blocks a required tool.
#[must_use]
pub fn resolve_json_schema_strict_sampling(
    tool: &Tool,
    supports_strict_mode: bool,
) -> StrictDecision {
    resolve_json_schema_strict_sampling_with(tool, supports_strict_mode, None)
}

/// `resolveJsonSchemaStrictSampling` with the provider's keyword veto.
#[must_use]
pub fn resolve_json_schema_strict_sampling_with(
    tool: &Tool,
    supports_strict_mode: bool,
    check: Option<UnsupportedStrictSchemaKeywordCheck<'_>>,
) -> StrictDecision {
    let Some(ConstrainedSampling::Config(ConstrainedSamplingConfig::JsonSchema { strict, .. })) =
        &tool.constrained_sampling
    else {
        return StrictDecision::NotStrict;
    };
    let required = *strict == SchemaStrictness::Require;
    if supports_strict_mode {
        match make_strict_json_schema_with(&tool.parameters, check) {
            Ok(_) => StrictDecision::Strict,
            Err(_) if required => StrictDecision::Impossible,
            Err(_) => StrictDecision::NotStrict,
        }
    } else if required {
        StrictDecision::Impossible
    } else {
        StrictDecision::NotStrict
    }
}

/// `prefersJsonSchemaStrictSampling`: whether a tool asks for strict mode only when possible.
#[must_use]
pub fn prefers_json_schema_strict_sampling(tool: &Tool) -> bool {
    matches!(
        &tool.constrained_sampling,
        Some(ConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: SchemaStrictness::Prefer,
                ..
            }
        ))
    )
}

/// The message the original throws for a tool that requires strict mode it cannot have.
#[must_use]
pub fn strict_mode_error(
    tool: &Tool,
    supports_strict_mode: bool,
    reason: Option<&UnsupportedStrictSchema>,
) -> String {
    match (supports_strict_mode, reason) {
        (true, Some(reason)) => format!(
            "Tool \"{}\" requires JSON-schema constrained sampling, but {}.",
            tool.name,
            reason.message()
        ),
        _ => format!(
            "Tool \"{}\" requires JSON-schema constrained sampling, but strict tools are unsupported.",
            tool.name
        ),
    }
}

/// The schema to send for a tool: the strict rewrite when asked for one and possible, else the original.
#[must_use]
pub fn json_schema_tool_parameters(tool: &Tool, strict: bool) -> JsonObject {
    if !strict {
        return tool.parameters.clone();
    }
    make_strict_json_schema(&tool.parameters).unwrap_or_else(|_| tool.parameters.clone())
}

/// `makeStrictJsonSchema`: rewrite a tool schema into the strict subset.
pub fn make_strict_json_schema(schema: &JsonObject) -> Result<JsonObject, UnsupportedStrictSchema> {
    make_strict_json_schema_with(schema, None)
}

/// `makeStrictJsonSchema` with the provider's keyword veto.
pub fn make_strict_json_schema_with(
    schema: &JsonObject,
    check: Option<UnsupportedStrictSchemaKeywordCheck<'_>>,
) -> Result<JsonObject, UnsupportedStrictSchema> {
    let mut cloned = schema.clone();
    make_node_strict(&mut cloned, check)?;
    if cloned.get("type").and_then(JsonValue::as_str) != Some("object") {
        return Err(UnsupportedStrictSchema(
            "root schema must have type object".to_string(),
        ));
    }
    Ok(cloned)
}

fn make_node_strict(
    schema: &mut JsonObject,
    check: Option<UnsupportedStrictSchemaKeywordCheck<'_>>,
) -> Result<(), UnsupportedStrictSchema> {
    for key in UNSUPPORTED_STRICT_KEYS {
        if schema.contains_key(key) {
            return Err(UnsupportedStrictSchema(format!(
                "{key} schemas are unsupported"
            )));
        }
    }
    if let Some(check) = check {
        for (key, value) in schema.iter_in_property_order() {
            if check(key, value) {
                return Err(UnsupportedStrictSchema(format!(
                    "{key}: {} is unsupported",
                    value.to_json_text()
                )));
            }
        }
    }
    // A node with no type, no `anyOf` and no `enum` is rejected: a bare `enum` counts as typed, a
    // bare `const` does not.
    if !schema.contains_key("type") && !schema.contains_key("anyOf") && !schema.contains_key("enum")
    {
        return Err(UnsupportedStrictSchema(
            "schemas without a type are unsupported".to_string(),
        ));
    }

    if let Some(any_of) = schema.get("anyOf").cloned() {
        let JsonValue::Array(variants) = any_of else {
            return Err(UnsupportedStrictSchema(
                "anyOf must contain at least one schema".to_string(),
            ));
        };
        if variants.is_empty() {
            return Err(UnsupportedStrictSchema(
                "anyOf must contain at least one schema".to_string(),
            ));
        }
        for variant in variants {
            if is_structured_schema(&variant) {
                return Err(UnsupportedStrictSchema(
                    "object and array unions are unsupported".to_string(),
                ));
            }
            let JsonValue::Object(mut variant) = variant else {
                return Err(UnsupportedStrictSchema(
                    "boolean schemas are unsupported".to_string(),
                ));
            };
            make_node_strict(&mut variant, check)?;
        }
    }

    if let Some(items) = schema.get("items").cloned() {
        let JsonValue::Object(mut items) = items else {
            return Err(UnsupportedStrictSchema(
                "tuple schemas are unsupported".to_string(),
            ));
        };
        make_node_strict(&mut items, check)?;
        schema.insert("items", JsonValue::Object(items));
    }

    let is_object_schema = schema.get("type").and_then(JsonValue::as_str) == Some("object");
    if schema.contains_key("properties") && !is_object_schema {
        return Err(UnsupportedStrictSchema(
            "properties require type object".to_string(),
        ));
    }
    if !is_object_schema {
        return Ok(());
    }
    match schema.get("additionalProperties") {
        None | Some(JsonValue::Bool(false)) => {}
        Some(_) => {
            return Err(UnsupportedStrictSchema(
                "schema-valued or true additionalProperties is unsupported".to_string(),
            ));
        }
    }
    let Some(JsonValue::Object(properties)) = schema.get("properties").cloned() else {
        if schema.contains_key("properties") {
            return Err(UnsupportedStrictSchema(
                "object properties must be a schema map".to_string(),
            ));
        }
        schema.insert("additionalProperties", JsonValue::Bool(false));
        schema.insert("required", JsonValue::Array(Vec::new()));
        return Ok(());
    };
    let required: Vec<String> = match schema.get("required") {
        None => Vec::new(),
        Some(JsonValue::Array(names)) => names
            .iter()
            .map(|name| {
                name.as_str().map(str::to_string).ok_or_else(|| {
                    UnsupportedStrictSchema("object required must be a string array".to_string())
                })
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(UnsupportedStrictSchema(
                "object required must be a string array".to_string(),
            ));
        }
    };
    let property_names: Vec<String> = properties.keys().map(str::to_string).collect();
    if required.iter().any(|name| !property_names.contains(name)) {
        return Err(UnsupportedStrictSchema(
            "required contains an unknown property".to_string(),
        ));
    }

    let mut strict_properties = JsonObject::new();
    for (key, property) in properties.iter() {
        let JsonValue::Object(mut property) = property.clone() else {
            return Err(UnsupportedStrictSchema(
                "boolean schemas are unsupported".to_string(),
            ));
        };
        make_node_strict(&mut property, check)?;
        if required.contains(&key.to_string())
            || schema_allows_null(&JsonValue::Object(property.clone()))
        {
            strict_properties.insert(key, JsonValue::Object(property));
        } else {
            // Every property becomes required, so an optional one is widened with `null` instead.
            let mut wrapper = JsonObject::new();
            wrapper.insert(
                "anyOf",
                JsonValue::Array(vec![JsonValue::Object(property), {
                    let mut null = JsonObject::new();
                    null.insert("type", JsonValue::from("null"));
                    JsonValue::Object(null)
                }]),
            );
            strict_properties.insert(key, JsonValue::Object(wrapper));
        }
    }
    schema.insert("properties", JsonValue::Object(strict_properties));
    schema.insert(
        "required",
        JsonValue::Array(property_names.into_iter().map(JsonValue::from).collect()),
    );
    schema.insert("additionalProperties", JsonValue::Bool(false));
    Ok(())
}

/// Whether a schema already accepts `null`, which is what makes widening it unnecessary.
fn schema_allows_null(schema: &JsonValue) -> bool {
    let Some(object) = schema.as_object() else {
        return false;
    };
    match object.get("type") {
        Some(JsonValue::String(name)) if name == "null" => return true,
        Some(JsonValue::Array(names)) if names.iter().any(|name| name.as_str() == Some("null")) => {
            return true;
        }
        _ => {}
    }
    if matches!(object.get("const"), Some(JsonValue::Null)) {
        return true;
    }
    if let Some(JsonValue::Array(values)) = object.get("enum")
        && values.iter().any(JsonValue::is_null)
    {
        return true;
    }
    match object.get("anyOf") {
        Some(JsonValue::Array(variants)) => variants.iter().any(schema_allows_null),
        _ => false,
    }
}

/// Whether a schema describes an object or an array, which a `anyOf` may not contain in strict mode.
fn is_structured_schema(schema: &JsonValue) -> bool {
    let Some(object) = schema.as_object() else {
        return false;
    };
    let types: Vec<&str> = match object.get("type") {
        Some(JsonValue::String(name)) => vec![name.as_str()],
        Some(JsonValue::Array(names)) => names.iter().filter_map(JsonValue::as_str).collect(),
        _ => Vec::new(),
    };
    types.contains(&"object")
        || types.contains(&"array")
        || object.contains_key("properties")
        || object.contains_key("items")
}

/// `GrammarConstrainedSampling`: the resolved grammar a tool asks the provider to enforce.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrammarConstrainedSampling {
    /// `"lark"` or `"regex"`.
    pub format: GrammarFormatName,
    /// The grammar text.
    pub definition: String,
    /// The one property the decoded input lands in.
    pub input_property: String,
}

/// The `format` a grammar tool is declared with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrammarFormatName {
    /// `"lark"`.
    Lark,
    /// `"regex"`.
    Regex,
}

impl GrammarFormatName {
    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lark => "lark",
            Self::Regex => "regex",
        }
    }
}

/// `resolveGrammarConstrainedSampling`: the grammar to send, or `None` when the tool is not one.
///
/// A grammar tool with no usable variant is a request the caller must fix, so it is an error rather
/// than a silent non-grammar tool.
pub fn resolve_grammar_constrained_sampling(
    tool: &Tool,
    supports_open_ai_grammar_tools: bool,
) -> Result<Option<GrammarConstrainedSampling>, String> {
    let Some(ConstrainedSampling::Config(ConstrainedSamplingConfig::Grammar { variants, .. })) =
        &tool.constrained_sampling
    else {
        return Ok(None);
    };
    if !supports_open_ai_grammar_tools {
        return Ok(None);
    }
    let lark = variants
        .openai_lark
        .as_deref()
        .filter(|text| !crate::js::trim(text).is_empty());
    let regex = variants
        .openai_regex
        .as_deref()
        .filter(|text| !crate::js::trim(text).is_empty());
    if lark.is_none() && regex.is_none() {
        return Err(format!(
            "Tool \"{}\" cannot use grammar constrained sampling: no supported grammar variant was provided.",
            tool.name
        ));
    }
    let has_lark = lark.is_some();
    let input_property = infer_grammar_input_property(tool).map_err(|reason| {
        format!(
            "Tool \"{}\" cannot use grammar constrained sampling: {reason}.",
            tool.name
        )
    })?;
    Ok(Some(GrammarConstrainedSampling {
        format: if has_lark {
            GrammarFormatName::Lark
        } else {
            GrammarFormatName::Regex
        },
        definition: if has_lark {
            lark.expect("checked").to_string()
        } else {
            regex.expect("checked").to_string()
        },
        input_property,
    }))
}

/// `inferGrammarInputProperty`: the one required string property a grammar tool's schema names.
fn infer_grammar_input_property(tool: &Tool) -> Result<String, String> {
    if tool.parameters.get("type").and_then(JsonValue::as_str) != Some("object") {
        return Err("grammar constrained sampling requires an object parameter schema".to_string());
    }
    let required: Vec<&str> = match tool.parameters.get("required") {
        Some(JsonValue::Array(names)) => names.iter().filter_map(JsonValue::as_str).collect(),
        _ => Vec::new(),
    };
    if required.len() != 1 {
        return Err(
            "grammar constrained sampling requires exactly one required string property"
                .to_string(),
        );
    }
    let property = required[0];
    let Some(JsonValue::Object(properties)) = tool.parameters.get("properties") else {
        return Err(format!(
            "grammar constrained sampling requires a properties entry for {property}"
        ));
    };
    match properties.get(property) {
        None => Err(format!(
            "grammar constrained sampling requires a properties entry for {property}"
        )),
        Some(JsonValue::Object(schema))
            if schema.get("type").and_then(JsonValue::as_str) == Some("string") =>
        {
            Ok(property.to_string())
        }
        Some(_) => Err(format!(
            "grammar constrained sampling property {property} must have type string"
        )),
    }
}

/// `createGrammarToolInputProperties`: the tool name to input property a grammar tool decodes into.
///
/// A failing grammar tool has no entry: the original's map is built once, before the request, and its
/// throw happens there. The port reports the same failure as a request error instead (see
/// [`resolve_grammar_constrained_sampling`]), so this collects only what resolves.
#[must_use]
pub fn create_grammar_tool_input_properties(
    tools: &[Tool],
    supports_open_ai_grammar_tools: bool,
) -> HashMap<String, String> {
    let mut properties = HashMap::new();
    for tool in tools {
        if let Ok(Some(grammar)) =
            resolve_grammar_constrained_sampling(tool, supports_open_ai_grammar_tools)
        {
            properties.insert(tool.name.clone(), grammar.input_property);
        }
    }
    properties
}

/// `getGrammarToolInput`: the string argument a grammar tool call carries.
pub fn get_grammar_tool_input(
    tool_name: &str,
    arguments: &JsonObject,
    input_property: &str,
) -> Result<String, String> {
    match arguments.get(input_property) {
        Some(JsonValue::String(value)) => Ok(value.clone()),
        _ => Err(format!(
            "Grammar tool call \"{tool_name}\" requires argument \"{input_property}\" to be a string."
        )),
    }
}

/// `GrammarToolInputJsonBuffer`: the streamed grammar input, and whether its JSON has opened and closed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GrammarToolInputJsonBuffer {
    /// The input text so far.
    pub input: String,
    /// Whether the leading `{"<property>":"` was written.
    pub started: bool,
    /// Whether the closing `"}` was written.
    pub closed: bool,
}

impl GrammarToolInputJsonBuffer {
    /// A fresh, unstarted buffer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `grammarToolInputJsonStart`: the opening text, once.
    fn start(&mut self, input_property: &str) -> String {
        if self.started {
            return String::new();
        }
        self.started = true;
        // `{` + `JSON.stringify(property)` + `:"`, which is what the original concatenates.
        format!("{{{}:\"", JsonValue::from(input_property).to_json_text())
    }
}

/// `appendGrammarToolInputJsonDelta`: the JSON text an input delta contributes.
///
/// The delta is JSON-escaped without its own surrounding quotes, so the assembled text is one valid
/// JSON string. `None` for an empty delta, which contributes nothing.
pub fn append_grammar_tool_input_json_delta(
    buffer: &mut GrammarToolInputJsonBuffer,
    input_property: &str,
    input_delta: &str,
) -> Result<Option<String>, String> {
    if buffer.closed {
        return Err(format!(
            "grammar tool input for property \"{input_property}\" changed after it was closed"
        ));
    }
    if input_delta.is_empty() {
        return Ok(None);
    }
    buffer.input.push_str(input_delta);
    let escaped = JsonValue::from(input_delta).to_json_text();
    let inner = &escaped[1..escaped.len() - 1];
    Ok(Some(format!("{}{inner}", buffer.start(input_property))))
}

/// `closeGrammarToolInputJson`: the remaining JSON text, or `None` when there is nothing to add.
pub fn close_grammar_tool_input_json(
    buffer: &mut GrammarToolInputJsonBuffer,
    input_property: &str,
    final_input: Option<&str>,
) -> Result<Option<String>, String> {
    if buffer.closed {
        if final_input.is_none() || final_input == Some(buffer.input.as_str()) {
            return Ok(None);
        }
        return Err(format!(
            "grammar tool input for property \"{input_property}\" changed after it was closed"
        ));
    }
    if let Some(final_input) = final_input
        && !final_input.starts_with(&buffer.input)
    {
        return Err(format!(
            "grammar tool input for property \"{input_property}\" changed non-monotonically"
        ));
    }
    let rest = match final_input {
        None => "",
        Some(final_input) => &final_input[buffer.input.len()..],
    };
    if let Some(final_input) = final_input {
        buffer.input = final_input.to_string();
    }
    buffer.closed = true;
    let escaped = JsonValue::from(rest).to_json_text();
    let inner = &escaped[1..escaped.len() - 1];
    Ok(Some(format!("{}{inner}\"}}", buffer.start(input_property))))
}

/// `shortHash`: the 32-bit hash the Mistral adapter derives a tool-call id with.
///
/// Two 32-bit lanes, the same `Math.imul` sequence the original runs, returned as
/// `<h2 base36><h1 base36>`. Byte-for-byte identical output is the requirement: an id derived
/// differently is a different id in the transcript.
#[must_use]
pub fn short_hash(text: &str) -> String {
    let mut h1: u32 = 0xdead_beef;
    let mut h2: u32 = 0x41c6_ce57;
    for unit in text.encode_utf16() {
        let ch = u32::from(unit);
        h1 = (h1 ^ ch).wrapping_mul(2_654_435_761);
        h2 = (h2 ^ ch).wrapping_mul(1_597_334_677);
    }
    h1 = (h1 ^ (h1 >> 16)).wrapping_mul(2_246_822_507)
        ^ (h2 ^ (h2 >> 13)).wrapping_mul(3_266_489_909);
    h2 = (h2 ^ (h2 >> 16)).wrapping_mul(2_246_822_507)
        ^ (h1 ^ (h1 >> 13)).wrapping_mul(3_266_489_909);
    format!(
        "{}{}",
        crate::js::format_base36(h2),
        crate::js::format_base36(h1)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::tool::{GrammarVariants, Tool};

    fn schema(json: &str) -> JsonObject {
        serde_json::from_str(json).expect("schema")
    }

    #[test]
    fn a_flat_object_becomes_strict() {
        let strict = make_strict_json_schema(&schema(
            r#"{"type":"object","properties":{"path":{"type":"string"},"limit":{"type":"number"}},"required":["path"]}"#,
        ))
        .expect("strict");
        assert_eq!(
            serde_json::to_string(&strict).unwrap(),
            r#"{"type":"object","properties":{"path":{"type":"string"},"limit":{"anyOf":[{"type":"number"},{"type":"null"}]}},"required":["path","limit"],"additionalProperties":false}"#
        );
    }

    #[test]
    fn a_nullable_property_is_not_widened_twice() {
        let strict = make_strict_json_schema(&schema(
            r#"{"type":"object","properties":{"a":{"type":["string","null"]}}}"#,
        ))
        .expect("strict");
        assert_eq!(
            serde_json::to_string(&strict).unwrap(),
            r#"{"type":"object","properties":{"a":{"type":["string","null"]}},"required":["a"],"additionalProperties":false}"#
        );
    }

    #[test]
    fn an_unsupported_keyword_fails_with_the_original_reason() {
        for (keyword, reason) in [
            ("oneOf", "oneOf schemas are unsupported"),
            ("$ref", "$ref schemas are unsupported"),
            ("not", "not schemas are unsupported"),
        ] {
            let document =
                format!(r#"{{"type":"object","properties":{{"a":{{"{keyword}":{{}}}}}}}}"#);
            let error = make_strict_json_schema(&schema(&document)).unwrap_err();
            assert_eq!(error.message(), reason);
        }
    }

    #[test]
    fn a_root_that_is_not_an_object_fails() {
        let error = make_strict_json_schema(&schema(r#"{"type":"string"}"#)).unwrap_err();
        assert_eq!(error.message(), "root schema must have type object");
    }

    #[test]
    fn an_untyped_node_fails_but_a_bare_enum_does_not() {
        let error = make_strict_json_schema(&schema(r#"{"type":"object","properties":{"a":{}}}"#))
            .unwrap_err();
        assert_eq!(error.message(), "schemas without a type are unsupported");

        let strict = make_strict_json_schema(&schema(
            r#"{"type":"object","properties":{"a":{"enum":["x","y"]}}}"#,
        ))
        .expect("strict");
        // Not in `required`, so it is widened with `null` like any other optional property; what the
        // enum bought it is that the rewrite does not reject the node for having no `type`.
        assert_eq!(
            serde_json::to_string(&strict).unwrap(),
            r#"{"type":"object","properties":{"a":{"anyOf":[{"enum":["x","y"]},{"type":"null"}]}},"required":["a"],"additionalProperties":false}"#
        );
    }

    #[test]
    fn a_required_property_that_does_not_exist_fails() {
        let error = make_strict_json_schema(&schema(
            r#"{"type":"object","properties":{"a":{"type":"string"}},"required":["b"]}"#,
        ))
        .unwrap_err();
        assert_eq!(error.message(), "required contains an unknown property");
    }

    fn tool(constrained: Option<ConstrainedSampling>) -> Tool {
        let mut tool = Tool::new(
            "write",
            "Write a file",
            schema(
                r#"{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}"#,
            ),
        );
        tool.constrained_sampling = constrained;
        tool
    }

    #[test]
    fn preference_falls_back_and_requirement_fails() {
        let prefer = tool(Some(ConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: SchemaStrictness::Prefer,
                extra: dpi_ai_core::Extra::new(),
            },
        )));
        assert_eq!(
            resolve_json_schema_strict_sampling(&prefer, true),
            StrictDecision::Strict
        );
        assert_eq!(
            resolve_json_schema_strict_sampling(&prefer, false),
            StrictDecision::NotStrict
        );

        let require = tool(Some(ConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: SchemaStrictness::Require,
                extra: dpi_ai_core::Extra::new(),
            },
        )));
        assert_eq!(
            resolve_json_schema_strict_sampling(&require, false),
            StrictDecision::Impossible
        );
        assert_eq!(
            strict_mode_error(&require, false, None),
            "Tool \"write\" requires JSON-schema constrained sampling, but strict tools are unsupported."
        );
        assert_eq!(
            resolve_json_schema_strict_sampling(&tool(None), true),
            StrictDecision::NotStrict
        );
    }

    #[test]
    fn a_grammar_config_is_not_a_json_schema_one() {
        let grammar = tool(Some(ConstrainedSampling::Config(
            ConstrainedSamplingConfig::Grammar {
                variants: GrammarVariants {
                    openai_lark: Some("start: x".to_string()),
                    ..GrammarVariants::default()
                },
                extra: dpi_ai_core::Extra::new(),
            },
        )));
        assert_eq!(
            resolve_json_schema_strict_sampling(&grammar, true),
            StrictDecision::NotStrict
        );
    }

    #[test]
    fn an_explicitly_disabled_tool_is_not_strict() {
        assert_eq!(
            resolve_json_schema_strict_sampling(
                &tool(Some(ConstrainedSampling::Disabled(false))),
                true
            ),
            StrictDecision::NotStrict
        );
    }
}
