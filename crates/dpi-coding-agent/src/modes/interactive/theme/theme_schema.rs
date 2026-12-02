// The theme document (`theme.json`) as a schema, and the check a theme file is held to.
//
// `modes/interactive/theme/theme-schema.ts` exists to keep TypeBox out of `theme.ts`: looking up a
// palette needs no validator, so a presentation that only uses built-in themes never loads one.
// This module keeps that split. [`theme_json_schema`] is `ThemeJsonSchema`, [`check_theme_json`] is
// `Compile(ThemeJsonSchema).Check`, [`theme_json_schema_json`] is `JSON.stringify` of it (the body of
// the published `schemas/theme.schema.json` before `generate-schemas.ts` adds `$id`/`$defs`), and
// [`validate_theme_json`] is the function `main.ts` installs as the validator.
//
// ## What the schema is built from
//
// The `colors` object's members are not written out here: they are [`crate::modes::interactive::theme::theme_tokens::THEME_TOKENS`],
// in table order, with the token's own description and optionality. That is what makes the table and
// the schema one definition rather than two: a token added to the table appears in the schema, and a
// token with a fallback is `Type.Optional`. [`ColorValueSchema`] is the one value type every member
// shares - a string (a hex, OKLCH or OKHSL color, a variable reference, or the empty string for the
// terminal default) or a 0-255 palette index.
//
// ## The two messages
//
// `validateThemeJson` reports two ways, and both are ported verbatim because they are what a theme
// author reads. A name containing `/` gets its own message before the schema is consulted, since the
// schema's `pattern` would report it less clearly. A schema failure is grouped: missing `colors`
// members are listed sorted, once, under "Missing required color tokens", and everything else under
// "Other errors" with its JSON Pointer.

use std::sync::OnceLock;

use dpi_ai_core::JsonValue;

use crate::modes::interactive::theme::theme_tokens::THEME_TOKENS;
use crate::typebox::{self, Property, Schema, SchemaError, StringPattern, optional, required};

/// TypeBox's default `maxErrors`: the number of validation errors `Errors()` reports before it stops.
const MAX_ERRORS: usize = 8;

/// `ColorValueSchema`: a color string, or a 0-255 palette index.
#[must_use]
pub fn color_value_schema() -> &'static Schema {
    static SCHEMA: OnceLock<Schema> = OnceLock::new();
    SCHEMA.get_or_init(|| color_value(None))
}

/// `ThemeJsonSchema`, built once as the original builds it once at module load.
#[must_use]
pub fn theme_json_schema() -> &'static Schema {
    static SCHEMA: OnceLock<Schema> = OnceLock::new();
    SCHEMA.get_or_init(build_theme_json_schema)
}

/// `Compile(ThemeJsonSchema).Check(value)`.
#[must_use]
pub fn check_theme_json(value: &JsonValue) -> bool {
    typebox::check(theme_json_schema(), value)
}

/// `JSON.stringify(ThemeJsonSchema)`: the schema as the generated artifact states it.
#[must_use]
pub fn theme_json_schema_json() -> JsonValue {
    typebox::to_json_schema(theme_json_schema())
}

/// Why [`validate_theme_json`] refused a document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeJsonError {
    /// The message the original throws.
    message: String,
}

impl ThemeJsonError {
    /// The message, which is what the user is shown.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for ThemeJsonError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ThemeJsonError {}

/// `validateThemeJson(label, json)`: refuses a document that is not a theme, with the message that
/// names what is wrong.
///
/// The original returns its argument (a cast, not a conversion), so a successful check answers `Ok`
/// and the caller keeps the document it already owns. `label` is the file's name, which the message
/// carries so a user knows which theme file is at fault.
pub fn validate_theme_json(label: &str, json: &JsonValue) -> Result<(), ThemeJsonError> {
    // A name with `/` is checked before the schema so the message can say why: `/` is reserved for
    // the automatic light/dark theme settings, and the schema's `pattern` failure is a poor report
    // of that.
    if let Some(name) = json.get("name").and_then(JsonValue::as_str) {
        if name.contains('/') {
            return Err(ThemeJsonError {
                message: format!(
                    "Invalid theme name \"{name}\": theme names cannot contain \"/\" because it is \
                     reserved for automatic light/dark theme settings."
                ),
            });
        }
    }

    if check_theme_json(json) {
        return Ok(());
    }

    let mut missing_colors: Vec<String> = Vec::new();
    let mut other_errors: Vec<String> = Vec::new();
    // `Compile(...).Errors(...)` stops collecting once TypeBox's `maxErrors` (8, the library default)
    // is reached, so a document with sixteen unknown tokens reports the first eight. The cap belongs
    // to the validator's report, not to the check: `Check` still sees every failure.
    for error in typebox::errors(theme_json_schema(), json)
        .into_iter()
        .take(MAX_ERRORS)
    {
        if is_missing_colors_failure(&error) {
            if let typebox::ErrorParams::RequiredProperties { properties } = &error.params {
                for property in properties {
                    let name = (*property).to_owned();
                    if !missing_colors.contains(&name) {
                        missing_colors.push(name);
                    }
                }
            }
            continue;
        }
        other_errors.push(format!(
            "  - {}: {}",
            instance_path(&error),
            error.message()
        ));
    }
    // `Array.from(set).sort()`: code-unit order, which for the token names is plain byte order.
    missing_colors.sort();

    let mut message = format!("Invalid theme \"{label}\":\n");
    if !missing_colors.is_empty() {
        message.push_str("\nMissing required color tokens:\n");
        message.push_str(
            &missing_colors
                .iter()
                .map(|color| format!("  - {color}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        message.push_str("\n\nPlease add these colors to your theme's \"colors\" object.");
        message.push_str("\nSee the built-in themes (dark.json, light.json) for reference values.");
    }
    if !other_errors.is_empty() {
        message.push_str(&format!("\n\nOther errors:\n{}", other_errors.join("\n")));
    }
    Err(ThemeJsonError { message })
}

/// The error's `instancePath`, with `/` standing in for the value itself as the original renders it.
fn instance_path(error: &SchemaError) -> &str {
    if error.instance_path.is_empty() {
        "/"
    } else {
        &error.instance_path
    }
}

/// Whether a failure is the `colors` object's `required` report, which is the one validated
/// separately so it can be listed as missing tokens rather than as one long line.
fn is_missing_colors_failure(error: &SchemaError) -> bool {
    error.keyword == "required" && error.instance_path == "/colors"
}

/// `colorValue(description)`: a color string or a palette index.
fn color_value(description: Option<&'static str>) -> Schema {
    let schema = Schema::union(vec![
        Schema::string().described(
            "Hex color (#RGB or #RRGGBB), OKLCH or OKHSL color, variable reference, or empty string \
             for terminal default",
        ),
        Schema::integer()
            .minimum(0.0)
            .maximum(255.0)
            .described("256-color palette index (0-255)"),
    ]);
    match description {
        Some(text) => schema.described(text),
        None => schema,
    }
}

/// The `colors` object: one member per theme token, optional exactly when it has a fallback.
fn theme_colors_schema() -> Schema {
    let properties: Vec<Property> = THEME_TOKENS
        .iter()
        .map(|(name, descriptor)| {
            let schema = color_value(Some(descriptor.description));
            if descriptor.fallback.is_some() {
                optional(name, schema)
            } else {
                required(name, schema)
            }
        })
        .collect();
    // `Type.Unsafe<...>(Type.Object(...))` states the object as it is, so the `Unsafe` wrapper has no
    // other effect than to let the original name the checked type.
    Schema::closed_object(properties).described(
        "Theme color definitions (scrollbar, thinkingMax, and search highlight colors are optional \
         and use compatible fallbacks)",
    )
}

/// `ThemeJsonSchema`'s root object.
fn build_theme_json_schema() -> Schema {
    let export = Schema::closed_object(vec![
        optional("pageBg", color_value(Some("Page background color"))),
        optional(
            "cardBg",
            color_value(Some("Card/container background color")),
        ),
        optional(
            "infoBg",
            color_value(Some("Info sections background (system prompt, notices)")),
        ),
    ])
    .described(
        "Optional colors for HTML export (defaults derived from userMessageBg if not specified)",
    );

    Schema::closed_object(vec![
        optional(
            "$schema",
            Schema::string().described("JSON schema reference"),
        ),
        required(
            "name",
            Schema::patterned(StringPattern::NoSlashNonEmpty).described(
                "Theme name. Must not contain '/' because it is reserved for automatic light/dark \
                 theme settings.",
            ),
        ),
        optional(
            "appearance",
            Schema::union(vec![
                Schema::literal("dark"),
                Schema::literal("light"),
            ])
            .described(
                "Background the theme is designed for. Detected from the theme colors when omitted.",
            ),
        ),
        optional(
            "vars",
            Schema::record(color_value(None)).described("Reusable color variables"),
        ),
        required("colors", theme_colors_schema()),
        optional("export", export),
    ])
    .titled("dpi Coding Agent Theme")
    .described("Theme schema for dpi coding agent")
}

/// The keyword-and-order check the port relies on, stated once: an object the schema closes must say
/// so, and the schema is built from the token table rather than from a second list.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme_tokens::{THEME_TOKENS, required_tokens};

    fn value(text: &str) -> JsonValue {
        JsonValue::parse(text).expect("the test text is JSON")
    }

    #[test]
    fn the_root_closes_its_members_and_titles_itself() {
        let json = theme_json_schema_json();
        assert_eq!(
            json.get("title").and_then(JsonValue::as_str),
            Some("dpi Coding Agent Theme")
        );
        assert_eq!(
            json.get("additionalProperties")
                .and_then(JsonValue::as_bool),
            Some(false)
        );
        let required_names = json
            .get("required")
            .and_then(JsonValue::as_array)
            .expect("the root has required members");
        assert_eq!(
            required_names
                .iter()
                .filter_map(JsonValue::as_str)
                .collect::<Vec<_>>(),
            vec!["name", "colors"]
        );
    }

    #[test]
    fn the_colors_object_is_the_token_table() {
        let json = theme_json_schema_json();
        let properties = json
            .get("properties")
            .and_then(|value| value.get("colors"))
            .and_then(|value| value.get("properties"))
            .and_then(JsonValue::as_object)
            .expect("colors has properties");
        let names: Vec<&str> = properties.keys().collect();
        let expected: Vec<&str> = THEME_TOKENS.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, expected);

        let required_by_schema = json
            .get("properties")
            .and_then(|value| value.get("colors"))
            .and_then(|value| value.get("required"))
            .and_then(JsonValue::as_array)
            .expect("colors requires tokens");
        assert_eq!(
            required_by_schema
                .iter()
                .filter_map(JsonValue::as_str)
                .collect::<Vec<_>>(),
            required_tokens()
        );
    }

    #[test]
    fn a_minimal_theme_is_valid() {
        let mut colors = dpi_ai_core::JsonObject::new();
        for (name, descriptor) in THEME_TOKENS {
            if descriptor.fallback.is_none() {
                colors.insert(*name, "");
            }
        }
        let mut document = dpi_ai_core::JsonObject::new();
        document.insert("name", "minimal");
        document.insert("colors", JsonValue::Object(colors));
        let document = JsonValue::Object(document);
        assert!(check_theme_json(&document));
        assert!(validate_theme_json("minimal.json", &document).is_ok());
    }

    #[test]
    fn an_undeclared_member_is_refused() {
        assert!(!check_theme_json(&value(
            r#"{"name":"x","colors":{},"bogus":1}"#
        )));
        let errors = typebox::errors(theme_json_schema(), &value(r#"{"name":"x","colors":{}}"#));
        assert!(errors.iter().any(|error| error.keyword == "required"));
    }

    #[test]
    fn a_theme_name_with_a_slash_is_named_in_its_own_message() {
        let document = value(r#"{"name":"dark/light","colors":{}}"#);
        let error = validate_theme_json("dark.json", &document).expect_err("the name is refused");
        assert_eq!(
            error.message(),
            "Invalid theme name \"dark/light\": theme names cannot contain \"/\" because it is \
             reserved for automatic light/dark theme settings."
        );
    }

    #[test]
    fn a_schema_failure_groups_its_reports() {
        let document = value(r##"{"name":"x","colors":{"accent":"#fff"}}"##);
        let error = validate_theme_json("x.json", &document).expect_err("colors are missing");
        let message = error.message();
        assert!(
            message.starts_with("Invalid theme \"x.json\":\n\nMissing required color tokens:\n")
        );
        assert!(message.contains("  - bashMode"));
        assert!(message.contains("\n\nPlease add these colors to your theme's \"colors\" object."));
        assert!(!message.contains("Other errors"));
    }
}
