// Turning a tool call's argument text into arguments, tolerating the malformed text a model
// produces. Ported from `@earendil-works/pi-ai`'s `utils/json-parse.ts`.
//
// Two steps, in the original's order:
//
//   * `repair_json` fixes the two mistakes that make a model's JSON unparseable without changing its
//     meaning: a raw control character inside a string becomes its escape (`\n`, `\u0001`), and a
//     backslash before a character that is not a valid escape is doubled, so `\d` means a literal
//     backslash and a `d` rather than a parse error.
//   * `parse_json_with_repair` parses the text, and on failure parses the repaired text instead.
//
// A caller that needs the exact value of complete text uses this; a caller reading a *stream* uses
// [`crate::streaming_json`], which returns partial values without ever failing.
//
// Deviation: on failure the error *text* is not V8's. The original rethrows `JSON.parse`'s message
// ("Unterminated string in JSON at position 10 (line 1 column 11)"), which comes from the engine;
// `serde_json` words the same failure its own way. The decision (success or failure) and the
// `Received arguments:` block a model reads are identical, and `tools/suites/streaming_json.mjs`
// asserts exactly that, so a reader should not treat the two messages as interchangeable.

use crate::json::{JsonObject, JsonValue};

/// The escapes JSON allows after a backslash.
const VALID_JSON_ESCAPES: [char; 8] = ['"', '\\', '/', 'b', 'f', 'n', 'r', 't'];

/// What a tool call's argument text yielded: the arguments, or why they could not be read.
///
/// The original returns `Pick<ToolCall, "arguments" | "argumentsError">`, so a failure still carries
/// empty arguments and the model sees the error text.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCallArguments {
    /// The arguments. Empty when `arguments_error` is set.
    pub arguments: JsonObject,
    /// The error text a model reads, with the received text appended. `None` on success.
    pub arguments_error: Option<String>,
}

/// Repairs malformed JSON string literals by escaping raw control characters inside strings and
/// doubling backslashes before invalid escape characters.
#[must_use]
pub fn repair_json(text: &str) -> String {
    let mut repaired = String::with_capacity(text.len());
    let mut in_string = false;
    let characters: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        if !in_string {
            repaired.push(character);
            if character == '"' {
                in_string = true;
            }
            index += 1;
            continue;
        }
        if character == '"' {
            repaired.push(character);
            in_string = false;
            index += 1;
            continue;
        }
        if character == '\\' {
            let Some(next) = characters.get(index + 1).copied() else {
                // A trailing backslash would escape the closing quote the repair adds.
                repaired.push_str("\\\\");
                index += 1;
                continue;
            };
            if next == 'u' {
                let digits: String = characters.iter().skip(index + 2).take(4).collect();
                if digits.chars().count() == 4
                    && digits.chars().all(|digit| digit.is_ascii_hexdigit())
                {
                    repaired.push_str("\\u");
                    repaired.push_str(&digits);
                    index += 6;
                    continue;
                }
            }
            if VALID_JSON_ESCAPES.contains(&next) {
                repaired.push('\\');
                repaired.push(next);
                index += 2;
                continue;
            }
            repaired.push_str("\\\\");
            index += 1;
            continue;
        }
        if is_control_character(character) {
            repaired.push_str(&escape_control_character(character));
        } else {
            repaired.push(character);
        }
        index += 1;
    }
    repaired
}

/// Parses `text`, and on failure parses its repaired form.
///
/// A text that is already valid is parsed once; a text the repair leaves unchanged fails as the
/// original does, because there is nothing left to try.
pub fn parse_json_with_repair(text: &str) -> Result<JsonValue, crate::error::Error> {
    if let Ok(value) = JsonValue::parse(text) {
        return Ok(value);
    }
    let repaired = repair_json(text);
    if repaired == text {
        return Err(crate::error::Error::Json(format!(
            "the text is not JSON and repairing it changed nothing: {text}"
        )));
    }
    JsonValue::parse(&repaired).map_err(|error| crate::error::Error::Json(error.to_string()))
}

/// A tool call's argument text as arguments.
///
/// Empty text yields no arguments and no error: a tool call that has not streamed anything yet is
/// not a malformed one. A value that parses but is not an object is an error, because tool
/// arguments are always an object.
#[must_use]
pub fn parse_tool_call_arguments(text: Option<&str>) -> ToolCallArguments {
    let Some(text) = text else {
        return ToolCallArguments {
            arguments: JsonObject::new(),
            arguments_error: None,
        };
    };
    if text.trim().is_empty() {
        return ToolCallArguments {
            arguments: JsonObject::new(),
            arguments_error: None,
        };
    }
    match parse_json_with_repair(text) {
        Ok(JsonValue::Object(arguments)) => ToolCallArguments {
            arguments,
            arguments_error: None,
        },
        Ok(_) => ToolCallArguments {
            arguments: JsonObject::new(),
            arguments_error: Some(format!(
                "Tool arguments must be a JSON object\n\nReceived arguments:\n{text}"
            )),
        },
        Err(error) => ToolCallArguments {
            arguments: JsonObject::new(),
            arguments_error: Some(format!("{error}\n\nReceived arguments:\n{text}")),
        },
    }
}

fn is_control_character(character: char) -> bool {
    (character as u32) <= 0x1f
}

/// A control character's JSON escape.
fn escape_control_character(character: char) -> String {
    match character {
        '\u{8}' => String::from("\\b"),
        '\u{c}' => String::from("\\f"),
        '\n' => String::from("\\n"),
        '\r' => String::from("\\r"),
        '\t' => String::from("\\t"),
        other => format!("\\u{:04x}", other as u32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_json_is_untouched() {
        assert_eq!(repair_json(r#"{"a": "b"}"#), r#"{"a": "b"}"#);
        assert!(parse_json_with_repair("01").is_err());
    }

    #[test]
    fn a_raw_control_character_is_escaped() {
        let text = "{\"a\": \"x\ny\"}";
        assert_eq!(repair_json(text), r#"{"a": "x\ny"}"#);
        assert!(parse_json_with_repair(text).is_ok());
    }

    #[test]
    fn an_invalid_escape_is_doubled() {
        let text = r#"{"a": "x\dy"}"#;
        assert_eq!(repair_json(text), r#"{"a": "x\\dy"}"#);
        assert!(parse_json_with_repair(text).is_ok());
    }

    #[test]
    fn a_valid_escape_is_kept() {
        let text = r#"{"a": "x\u00e9y\t"}"#;
        assert_eq!(repair_json(text), text);
    }

    #[test]
    fn a_trailing_backslash_is_doubled() {
        assert_eq!(repair_json("{\"a\": \"x\\"), "{\"a\": \"x\\\\");
    }

    #[test]
    fn empty_argument_text_is_no_arguments() {
        let parsed = parse_tool_call_arguments(Some("  "));
        assert_eq!(parsed.arguments, JsonObject::new());
        assert_eq!(parsed.arguments_error, None);
        assert_eq!(parse_tool_call_arguments(None).arguments, JsonObject::new());
    }

    #[test]
    fn a_non_object_is_an_error() {
        let parsed = parse_tool_call_arguments(Some("[1, 2]"));
        assert_eq!(parsed.arguments, JsonObject::new());
        assert_eq!(
            parsed.arguments_error.as_deref(),
            Some("Tool arguments must be a JSON object\n\nReceived arguments:\n[1, 2]")
        );
    }

    #[test]
    fn unrepairable_text_is_an_error_that_shows_it() {
        let parsed = parse_tool_call_arguments(Some("not json"));
        assert_eq!(parsed.arguments, JsonObject::new());
        let error = parsed.arguments_error.expect("an error");
        assert!(
            error.ends_with("\n\nReceived arguments:\nnot json"),
            "{error}"
        );
    }
}
