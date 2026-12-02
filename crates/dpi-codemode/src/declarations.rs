// TypeScript declarations for the script-visible API, rendered from JSON Schema.
//
// This module is a pure function of the tool table, and the only part of the package a model reads
// before it writes a script. Everything here is byte-for-byte ported: property order is sorted,
// comments carry descriptions and constraint tags, local `$ref`s are expanded with a budget, and a
// type over the size limit is re-rendered without tags and then as `unknown`.
//
// Schemas only shape the declarations; values are not validated against them.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::identifier::{is_identifier, to_identifier};

/// Indentation for one nesting level, matching the original's `INDENT`.
const INDENT: &str = "  ";

/// Largest rendered input type, in characters, before it becomes `unknown`.
pub const DEFAULT_INPUT_SCHEMA_MAX_CHARS: usize = 16_000;

/// Local `$ref` expansions per rendered schema, so shared definitions cannot blow up the output.
const MAX_REF_EXPANSIONS: usize = 32;

/// JSON Schema keywords with a number or string value shown as `@keyword value` property tags.
const TAG_KEYWORDS: [&str; 11] = [
    "minimum",
    "exclusiveMinimum",
    "maximum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "pattern",
    "format",
    "minItems",
    "maxItems",
];

/// Longest property tag; longer ones (large defaults, long patterns) are left out.
const MAX_TAG_CHARS: usize = 80;

/// A tool or global as the declaration renderer sees it: only the fields that shape text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Declaration {
    /// The registered name; the identifier is derived from it.
    pub name: String,
    /// Rendered as a doc comment.
    pub description: Option<String>,
    /// Schema of the single argument.
    pub input_schema: Option<Value>,
    /// Schema of the resolved value.
    pub output_schema: Option<Value>,
    /// Globals only: replaces the rendering from the schemas, e.g. `(type: string): Promise<X>`.
    pub signature: Option<String>,
}

/// What [`render_declarations`] is given: the tools and globals of a sandbox.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeclarationSet {
    /// Tools, rendered as members of `declare const tools`.
    pub tools: Vec<Declaration>,
    /// Globals, rendered as `declare function` or as members of a namespace object.
    pub globals: Vec<Declaration>,
}

/// Render TypeScript declarations for the script-visible API.
///
/// Tools become members of `declare const tools`, globals become `declare function` statements, and
/// `ns.member` globals become members of `declare const ns`. Sections are separated by a blank line,
/// and a namespace is emitted where its first member appears.
pub fn render_declarations(set: &DeclarationSet) -> String {
    let mut sections: Vec<String> = Vec::new();
    if !set.tools.is_empty() {
        let members: Vec<String> = set
            .tools
            .iter()
            .map(|tool| {
                format!(
                    "{}{}",
                    doc_comment(tool.description.as_deref(), INDENT),
                    INDENT
                ) + &render_tool_signature(tool, None)
            })
            .collect();
        sections.push(format!(
            "declare const tools: {{\n{}\n}};",
            members.join("\n")
        ));
    }
    // A namespace keeps the members in the order they were registered, which is the order the
    // script's `Object.keys` sees, so insertion order rather than sorted order is what matters.
    let mut namespaces: Vec<(String, Vec<String>)> = Vec::new();
    for global in &set.globals {
        match global.name.split_once('.') {
            None => sections.push(render_global(
                &format!("declare function {}", global.name),
                global,
                "",
            )),
            Some((namespace, tail)) => {
                let rendered = render_global(tail, global, INDENT);
                match namespaces.iter_mut().find(|(name, _)| name == namespace) {
                    Some((_, members)) => members.push(rendered),
                    None => namespaces.push((namespace.to_string(), vec![rendered])),
                }
            }
        }
    }
    for (namespace, members) in namespaces {
        sections.push(format!(
            "declare const {namespace}: {{\n{}\n}};",
            members.join("\n")
        ));
    }
    sections.join("\n\n")
}

/// One tool as a member of `tools`: `name(args: T): Promise<R>;`, `unknown` where a schema is absent.
pub fn render_tool_signature(tool: &Declaration, input_max_chars: Option<usize>) -> String {
    let input = match &tool.input_schema {
        Some(schema) => schema_to_type(
            schema,
            Some(input_max_chars.unwrap_or(DEFAULT_INPUT_SCHEMA_MAX_CHARS)),
        ),
        None => "unknown".to_string(),
    };
    format!(
        "{}(args: {}): Promise<{}>;",
        to_identifier(&tool.name),
        input,
        render_tool_output_type(tool.output_schema.as_ref())
    )
}

/// A tool's sample: the description followed by the tool's declaration, for tool listings.
pub fn render_tool_sample(tool: &Declaration, input_max_chars: Option<usize>) -> String {
    let declaration = format!(
        "declare const tools: {{ {} }};",
        render_tool_signature(tool, input_max_chars)
    );
    format!(
        "{}\n\ncodemode tool declaration:\n```ts\n{declaration}\n```",
        tool.description.as_deref().map_or("", str::trim)
    )
}

/// The type a tool call resolves to: the output schema's type, and `unknown` without a schema.
pub fn render_tool_output_type(schema: Option<&Value>) -> String {
    match schema {
        None => "unknown".to_string(),
        Some(schema) => schema_to_type(schema, None),
    }
}

fn render_global(head: &str, global: &Declaration, indent: &str) -> String {
    if let Some(signature) = &global.signature {
        return format!(
            "{}{indent}{head}{signature};",
            doc_comment(global.description.as_deref(), indent)
        );
    }
    let input = match &global.input_schema {
        Some(schema) => schema_to_type(schema, None),
        None => "unknown".to_string(),
    };
    let output = match &global.output_schema {
        Some(schema) => schema_to_type(schema, None),
        None => "unknown".to_string(),
    };
    format!(
        "{}{indent}{head}(args: {input}): Promise<{output}>;",
        doc_comment(global.description.as_deref(), indent)
    )
}

fn doc_comment(description: Option<&str>, indent: &str) -> String {
    let text = description.map_or("", str::trim);
    if text.is_empty() {
        return String::new();
    }
    // A description that closes a comment early would truncate the declaration; escaping the
    // terminator keeps the text and the code apart.
    let text = text.replace("*/", "*\\/");
    let lines: Vec<&str> = text.split(['\r', '\n']).collect();
    if lines.len() == 1 {
        return format!("{indent}/** {} */\n", lines[0]);
    }
    let body: Vec<String> = lines
        .iter()
        .map(|line| {
            if line.is_empty() {
                format!("{indent} *")
            } else {
                format!("{indent} * {line}")
            }
        })
        .collect();
    format!("{indent}/**\n{}\n{indent} */\n", body.join("\n"))
}

fn property_key(name: &str) -> String {
    if is_identifier(name) {
        name.to_string()
    } else {
        serde_json::to_string(name).expect("a string always serializes")
    }
}

fn union(types: Vec<String>) -> String {
    let mut unique: Vec<String> = Vec::new();
    for candidate in types {
        if !unique.contains(&candidate) {
            unique.push(candidate);
        }
    }
    if unique.iter().any(|entry| entry == "unknown") {
        return "unknown".to_string();
    }
    if unique.is_empty() {
        return "never".to_string();
    }
    unique.join(" | ")
}

/// Convert a JSON Schema to a TypeScript type expression.
///
/// Objects render on one line (`{ a: string; b?: number; }`) with properties sorted by name, or one
/// property per line with `//` comments when a property has a description or constraints the type
/// cannot express. A result longer than `max_chars` is rendered again without the constraint tags,
/// and as `unknown` if it is still too long.
pub fn schema_to_type(schema: &Value, max_chars: Option<usize>) -> String {
    let render = |tags: bool| to_type(schema, &mut SchemaContext::new(schema, tags));
    let typed = render(true);
    let Some(max_chars) = max_chars else {
        return typed;
    };
    if typed.chars().count() <= max_chars {
        return typed;
    }
    let untagged = render(false);
    if untagged.chars().count() <= max_chars {
        untagged
    } else {
        "unknown".to_string()
    }
}

/// The state one `schema_to_type` call carries: the root for `$ref` resolution, the references on
/// the current path, the expansion count, and whether tags are rendered.
struct SchemaContext<'a> {
    root: &'a Value,
    resolving: Vec<String>,
    expansions: usize,
    tags: bool,
}

impl<'a> SchemaContext<'a> {
    fn new(root: &'a Value, tags: bool) -> Self {
        Self {
            root,
            resolving: Vec::new(),
            expansions: 0,
            tags,
        }
    }
}

/// The subschema a local `$ref` names in `root`.
///
/// Remote references and references that name nothing return `None`. Pointer segments are
/// URI-decoded and JSON Pointer unescaped (`~1` is `/`, `~0` is `~` in that order), and a malformed
/// escape names nothing rather than failing the caller: schemas come from tools and MCP servers.
pub fn resolve_schema_ref(reference: &str, root: &Value) -> Option<Value> {
    if reference != "#" && !reference.starts_with("#/") {
        return None;
    }
    let mut current = root;
    for segment in reference
        .get(2..)
        .unwrap_or("")
        .split('/')
        .filter(|segment| !segment.is_empty())
    {
        let decoded = crate::url_decode::decode(segment)?;
        let key = decoded.replace("~1", "/").replace("~0", "~");
        current = match current {
            Value::Object(fields) => fields.get(&key)?,
            _ => return None,
        };
    }
    match current {
        Value::Bool(_) | Value::Object(_) => Some(current.clone()),
        _ => None,
    }
}

fn to_type(schema: &Value, context: &mut SchemaContext<'_>) -> String {
    match schema {
        Value::Bool(true) => return "unknown".to_string(),
        Value::Bool(false) => return "never".to_string(),
        Value::Object(_) => {}
        _ => return "unknown".to_string(),
    }
    let fields = schema.as_object().expect("checked above");
    if let Some(reference) = fields.get("$ref").and_then(Value::as_str) {
        if context.resolving.iter().any(|open| open == reference)
            || context.expansions >= MAX_REF_EXPANSIONS
        {
            return "unknown".to_string();
        }
        let Some(target) = resolve_schema_ref(reference, context.root) else {
            return "unknown".to_string();
        };
        context.expansions += 1;
        context.resolving.push(reference.to_string());
        let rendered = to_type(&target, context);
        context.resolving.pop();
        return rendered;
    }

    if let Some(constant) = fields.get("const") {
        return json_literal(constant);
    }
    if let Some(Value::Array(values)) = fields.get("enum") {
        return union(values.iter().map(json_literal).collect());
    }

    let variants = fields
        .get("anyOf")
        .and_then(Value::as_array)
        .or_else(|| fields.get("oneOf").and_then(Value::as_array));
    if let Some(variants) = variants {
        return union(
            variants
                .iter()
                .map(|entry| to_type(entry, context))
                .collect(),
        );
    }
    if let Some(Value::Array(parts)) = fields.get("allOf") {
        let rendered: Vec<String> = parts
            .iter()
            .map(|part| to_type(part, context))
            .filter(|part| part != "unknown")
            .collect();
        if rendered.is_empty() {
            return "unknown".to_string();
        }
        return rendered
            .into_iter()
            .map(|part| {
                if part.contains(" | ") {
                    format!("({part})")
                } else {
                    part
                }
            })
            .collect::<Vec<String>>()
            .join(" & ");
    }

    match fields.get("type") {
        Some(Value::Array(types)) => {
            let mut rendered = Vec::new();
            for entry in types {
                let mut narrowed = fields.clone();
                narrowed.insert("type".to_string(), entry.clone());
                rendered.push(to_type(&Value::Object(narrowed), context));
            }
            union(rendered)
        }
        Some(Value::String(kind)) => match kind.as_str() {
            "string" => "string".to_string(),
            "number" | "integer" => "number".to_string(),
            "boolean" => "boolean".to_string(),
            "null" => "null".to_string(),
            "array" => array_type(fields, context),
            "object" => object_type(fields, context),
            _ => "unknown".to_string(),
        },
        _ => {
            if fields.contains_key("properties")
                || fields.contains_key("additionalProperties")
                || fields.contains_key("required")
            {
                return object_type(fields, context);
            }
            if fields.contains_key("items") || fields.contains_key("prefixItems") {
                return array_type(fields, context);
            }
            "unknown".to_string()
        }
    }
}

/// A JSON value as a TypeScript literal: `"a"`, `1`, `null`, and `unknown` for a container.
fn json_literal(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(_) => crate::js_json::stringify(value),
        Value::String(text) => serde_json::to_string(text).expect("a string always serializes"),
        // `JSON.stringify` of an object or array is not a TypeScript literal, so the original
        // prints it as-is; a container const is unusual and this keeps the text recognizable.
        Value::Array(_) | Value::Object(_) => crate::js_json::stringify(value),
    }
}

fn array_type(fields: &serde_json::Map<String, Value>, context: &mut SchemaContext<'_>) -> String {
    if let Some(items) = fields.get("items") {
        if !items.is_array() {
            return format!("Array<{}>", to_type(items, context));
        }
    }
    let tuple: Vec<&Value> = fields
        .get("prefixItems")
        .and_then(Value::as_array)
        .map(|items| items.iter().collect())
        .or_else(|| {
            fields
                .get("items")
                .and_then(Value::as_array)
                .map(|items| items.iter().collect())
        })
        .unwrap_or_default();
    if !tuple.is_empty() {
        let rendered: Vec<String> = tuple.iter().map(|item| to_type(item, context)).collect();
        return format!("[{}]", rendered.join(", "));
    }
    "unknown[]".to_string()
}

fn description_of(property: &Value) -> String {
    property
        .as_object()
        .and_then(|fields| fields.get("description"))
        .and_then(Value::as_str)
        .map_or(String::new(), |text| text.trim().to_string())
}

/// Constraints of a property that its TypeScript type cannot express, as JSDoc-style tags.
///
/// `@integer @minimum 1 @maximum 100 @default 20`. Empty when there are none. Lower and upper
/// bounds collapse to the strictest one across the property and its single non-null `anyOf` branch,
/// because those constraints hold together.
fn constraint_tags(schema: &Value) -> String {
    let Some(property) = schema.as_object() else {
        return String::new();
    };
    // Optional fields such as Pydantic's `int | None` keep their constraints in the non-null branch.
    let variants = property
        .get("anyOf")
        .and_then(Value::as_array)
        .or_else(|| property.get("oneOf").and_then(Value::as_array));
    let non_null: Vec<&Value> = variants
        .map(|variants| {
            variants
                .iter()
                .filter(|variant| {
                    variant
                        .as_object()
                        .and_then(|fields| fields.get("type"))
                        .and_then(Value::as_str)
                        != Some("null")
                })
                .collect()
        })
        .unwrap_or_default();
    let branch = if non_null.len() == 1 {
        non_null.first().copied()
    } else {
        None
    };
    // Draft-04 and OpenAPI 3.0 make `minimum`/`maximum` exclusive with a boolean
    // `exclusiveMinimum`/`exclusiveMaximum`.
    let branches: Vec<serde_json::Map<String, Value>> = match branch.and_then(Value::as_object) {
        Some(branch) => vec![draft4_exclusives(property), draft4_exclusives(branch)],
        None => vec![draft4_exclusives(property)],
    };

    let mut tags: Vec<String> = Vec::new();
    let is_integer = |value: Option<&Value>| match value {
        Some(Value::String(kind)) => kind == "integer",
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind.as_str() == Some("integer")),
        _ => false,
    };
    if branches.iter().any(|branch| is_integer(branch.get("type"))) {
        tags.push("@integer".to_string());
    }
    for keyword in TAG_KEYWORDS {
        let values: Vec<&Value> = branches
            .iter()
            .filter_map(|branch| branch.get(keyword))
            .collect();
        let is_lower = matches!(
            keyword,
            "minimum" | "exclusiveMinimum" | "minLength" | "minItems"
        );
        let is_upper = matches!(
            keyword,
            "maximum" | "exclusiveMaximum" | "maxLength" | "maxItems"
        );
        if is_lower || is_upper {
            let numbers: Vec<f64> = values.iter().filter_map(|value| value.as_f64()).collect();
            if numbers.is_empty() {
                continue;
            }
            let bound = if is_lower {
                numbers.iter().copied().fold(f64::NEG_INFINITY, f64::max)
            } else {
                numbers.iter().copied().fold(f64::INFINITY, f64::min)
            };
            tags.push(format!(
                "@{keyword} {}",
                crate::js_number::number_to_string(bound)
            ));
            continue;
        }
        // `new Set(values)` then insertion order: the same value from both branches appears once.
        let mut seen: Vec<String> = Vec::new();
        for value in values {
            let rendered = match value {
                Value::Number(_) => Some(crate::js_number::number_to_string(
                    value.as_f64().expect("a JSON number is an f64"),
                )),
                Value::String(text) => Some(text.clone()),
                _ => None,
            };
            let Some(rendered) = rendered else { continue };
            if seen.contains(&rendered) {
                continue;
            }
            seen.push(rendered.clone());
            tags.push(format!("@{keyword} {rendered}"));
        }
    }
    if branches
        .iter()
        .any(|branch| branch.get("uniqueItems") == Some(&Value::Bool(true)))
    {
        tags.push("@uniqueItems".to_string());
    }
    // Annotations, unlike constraints, come from the property itself.
    match property.get("default") {
        Some(value) if !value.is_null() => {
            tags.push(format!("@default {}", crate::js_json::stringify(value)));
        }
        _ => {}
    }
    if property.get("deprecated") == Some(&Value::Bool(true)) {
        tags.push("@deprecated".to_string());
    }
    tags.into_iter()
        .filter(|tag| tag.chars().count() <= MAX_TAG_CHARS)
        .map(|tag| escape_line_terminators(&tag))
        .collect::<Vec<String>>()
        .join(" ")
}

/// A property's `minimum`/`maximum` folded into `exclusiveMinimum`/`exclusiveMaximum` when the
/// latter is the draft-04 boolean form.
fn draft4_exclusives(property: &serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    let mut folded = property.clone();
    if property.get("exclusiveMinimum") == Some(&Value::Bool(true)) {
        folded.insert(
            "exclusiveMinimum".to_string(),
            property.get("minimum").cloned().unwrap_or(Value::Null),
        );
        folded.remove("minimum");
    }
    if property.get("exclusiveMaximum") == Some(&Value::Bool(true)) {
        folded.insert(
            "exclusiveMaximum".to_string(),
            property.get("maximum").cloned().unwrap_or(Value::Null),
        );
        folded.remove("maximum");
    }
    folded
}

/// A `//` comment ends at a line terminator, so one inside a tag is written as `\uXXXX`.
fn escape_line_terminators(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\r' | '\n' | '\u{2028}' | '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", character as u32));
            }
            other => out.push(other),
        }
    }
    out
}

fn object_type(fields: &serde_json::Map<String, Value>, context: &mut SchemaContext<'_>) -> String {
    let properties: BTreeMap<&String, &Value> = match fields.get("properties") {
        Some(Value::Object(properties)) => properties.iter().collect(),
        _ => BTreeMap::new(),
    };
    let required: Vec<&str> = fields
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let names: Vec<&String> = properties.keys().copied().collect();
    let mut members: Vec<String> = names
        .iter()
        .map(|name| {
            let optional = if required.contains(&name.as_str()) {
                ""
            } else {
                "?"
            };
            format!(
                "{}{optional}: {};",
                property_key(name),
                to_type(properties[*name], context)
            )
        })
        .collect();
    // Mirrors the original's two rules: an `additionalProperties` that is not `false` adds an index
    // signature, and an object with no declared properties and no `additionalProperties` gets an
    // open one. `false` adds nothing.
    match fields.get("additionalProperties") {
        None => {
            if names.is_empty() {
                members.push("[key: string]: unknown;".to_string());
            }
        }
        Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => members.push("[key: string]: unknown;".to_string()),
        Some(additional) => {
            members.push(format!("[key: string]: {};", to_type(additional, context)))
        }
    }
    if members.is_empty() {
        return "{}".to_string();
    }
    let comments: Vec<Vec<String>> = names
        .iter()
        .map(|name| {
            let mut lines: Vec<String> = description_of(properties[*name])
                .split(['\r', '\n', '\u{2028}', '\u{2029}'])
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect();
            let tags = if context.tags {
                constraint_tags(properties[*name])
            } else {
                String::new()
            };
            if !tags.is_empty() {
                lines.push(tags);
            }
            lines
        })
        .collect();
    if !comments.iter().any(|comment| !comment.is_empty()) {
        return format!("{{ {} }}", members.join(" "));
    }

    let mut lines: Vec<String> = vec!["{".to_string()];
    for (index, comment) in comments.iter().enumerate() {
        for line in comment {
            lines.push(format!("{INDENT}// {line}"));
        }
        lines.push(format!(
            "{INDENT}{}",
            members[index].replace('\n', &format!("\n{INDENT}"))
        ));
    }
    for member in &members[names.len()..] {
        lines.push(format!("{INDENT}{member}"));
    }
    lines.push("}".to_string());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn primitives_literals_and_unions_render_as_typed() {
        assert_eq!(schema_to_type(&json!({"type": "string"}), None), "string");
        assert_eq!(schema_to_type(&json!({"type": "integer"}), None), "number");
        assert_eq!(
            schema_to_type(&json!({"type": ["string", "null"]}), None),
            "string | null"
        );
        assert_eq!(schema_to_type(&json!({"const": "a"}), None), "\"a\"");
        assert_eq!(
            schema_to_type(&json!({"enum": ["a", 1, null]}), None),
            "\"a\" | 1 | null"
        );
        assert_eq!(
            schema_to_type(&json!({"anyOf": [{"type": "string"}, {}]}), None),
            "unknown"
        );
        assert_eq!(
            schema_to_type(
                &json!({"allOf": [{"anyOf": [{"type": "string"}, {"type": "number"}]}, {"const": 1}]}),
                None
            ),
            "(string | number) & 1"
        );
        assert_eq!(schema_to_type(&json!(true), None), "unknown");
        assert_eq!(schema_to_type(&json!(false), None), "never");
    }

    #[test]
    fn objects_render_on_one_line_with_sorted_properties() {
        assert_eq!(
            schema_to_type(
                &json!({
                    "type": "object",
                    "properties": {"city": {"type": "string"}, "max-lines": {"type": "number"}},
                    "required": ["city"],
                    "additionalProperties": false
                }),
                None
            ),
            "{ city: string; \"max-lines\"?: number; }"
        );
        assert_eq!(
            schema_to_type(&json!({"type": "object"}), None),
            "{ [key: string]: unknown; }"
        );
        assert_eq!(
            schema_to_type(
                &json!({"type": "object", "properties": {}, "additionalProperties": false}),
                None
            ),
            "{}"
        );
    }

    #[test]
    fn descriptions_and_constraints_become_comment_lines() {
        assert_eq!(
            schema_to_type(
                &json!({
                    "type": "object",
                    "properties": {
                        "timeoutMs": {"type": "integer", "minimum": 0, "maximum": 30000, "default": 0, "description": "Wait in milliseconds."},
                        "id": {"type": "string", "pattern": "^[a-z]+$", "maxLength": 8}
                    },
                    "required": ["id"]
                }),
                None
            ),
            [
                "{",
                "  // @maxLength 8 @pattern ^[a-z]+$",
                "  id: string;",
                "  // Wait in milliseconds.",
                "  // @integer @minimum 0 @maximum 30000 @default 0",
                "  timeoutMs?: number;",
                "}",
            ]
            .join("\n")
        );
    }

    #[test]
    fn local_references_expand_and_recursive_ones_stop() {
        let schema = json!({
            "type": "object",
            "properties": {
                "item": {"$ref": "#/$defs/Item"},
                "remote": {"$ref": "https://example.com/schema.json"}
            },
            "required": ["item"],
            "$defs": {
                "Item": {"type": "object", "properties": {"id": {"type": "string"}, "parent": {"$ref": "#/$defs/Item"}}, "required": ["id"]}
            }
        });
        assert_eq!(
            schema_to_type(&schema, None),
            "{ item: { id: string; parent?: unknown; }; remote?: unknown; }"
        );
    }

    #[test]
    fn the_size_budget_drops_tags_then_gives_up() {
        let schema =
            json!({"type": "object", "properties": {"n": {"type": "integer", "minimum": 1}}});
        assert_eq!(
            schema_to_type(&schema, None),
            "{\n  // @integer @minimum 1\n  n?: number;\n}"
        );
        assert_eq!(schema_to_type(&schema, Some(20)), "{ n?: number; }");
        assert_eq!(schema_to_type(&schema, Some(10)), "unknown");
    }

    #[test]
    fn escaped_pointer_segments_resolve() {
        let root = json!({"$defs": {"a/b": {"type": "string"}, "c~d": {"type": "string"}, "e f": {"type": "string"}}});
        for reference in ["#/$defs/a~1b", "#/$defs/c~0d", "#/$defs/e%20f"] {
            assert_eq!(
                resolve_schema_ref(reference, &root),
                Some(json!({"type": "string"})),
                "{reference}"
            );
        }
        assert_eq!(resolve_schema_ref("#/$defs/missing", &root), None);
        assert_eq!(resolve_schema_ref("other.json#/$defs/x", &root), None);
    }

    #[test]
    fn declarations_render_tools_globals_and_namespaces() {
        let set = DeclarationSet {
            tools: vec![
                Declaration {
                    name: "read".to_string(),
                    description: Some("Read a file.\nSecond line.".to_string()),
                    input_schema: Some(
                        json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
                    ),
                    output_schema: Some(json!({"type": "string"})),
                    signature: None,
                },
                Declaration {
                    name: "remote-api".to_string(),
                    ..Declaration::default()
                },
            ],
            globals: vec![Declaration {
                name: "attach".to_string(),
                description: Some("Attach it.".to_string()),
                input_schema: Some(json!({"type": "string"})),
                ..Declaration::default()
            }],
        };
        assert_eq!(
            render_declarations(&set),
            [
                "declare const tools: {",
                "  /**",
                "   * Read a file.",
                "   * Second line.",
                "   */",
                "  read(args: { path: string; }): Promise<string>;",
                "  remote_api(args: unknown): Promise<unknown>;",
                "};",
                "",
                "/** Attach it. */",
                "declare function attach(args: string): Promise<unknown>;",
            ]
            .join("\n")
        );
    }
}
