// The codemode source format: JavaScript, optionally preceded by one `// @options:` line.
//
// ```js
// // @options: {"max_output_tokens": 2000, "timeout_ms": 30000}
// const source = await tools.read({ path: "package.json" });
// text(JSON.parse(source).name);
// ```
//
// The sandbox does not act on the options; the caller decides. What the sandbox format guarantees
// is that the options line is replaced by an *empty* line, so a stack trace's line numbers still
// point at the line the model wrote. Every rejection is a [`SourceError`] with the message the
// original uses, including the "found one on line N" case: a misplaced options line used to be
// ignored silently, which meant its timeout never applied.

use crate::js_string::{trim, trim_start};
use crate::source_grammar::SOURCE_GRAMMAR;

/// The prefix that marks the options line.
pub const OPTIONS_PREFIX: &str = "// @options:";

/// The largest delay a deadline can express, which bounds `timeout_ms`.
const MAX_TIMEOUT_MS: u64 = 2_147_483_647;

/// Largest integer JavaScript calls "safe", which bounds `max_output_tokens`.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

const SUPPORTED_FIELDS_TEXT: &str = "`max_output_tokens` and `timeout_ms`";

/// A source-format rejection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceError {
    message: String,
}

impl SourceError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The message the caller shows, identical to the original's.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for SourceError {}

/// The options the script's first line asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceOptions {
    /// Token budget for the script's output, when the caller set one.
    pub max_output_tokens: Option<u64>,
    /// Hard deadline for the whole script in milliseconds, including tool calls.
    pub timeout_ms: Option<u64>,
}

/// A parsed source: the code to run, with the options line blanked, and the options it named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSource {
    /// The script, with the options line replaced by an empty line.
    pub code: String,
    /// The options the first line carried.
    pub options: SourceOptions,
}

/// The Lark grammar for providers with grammar-constrained tool input.
///
/// It fixes the shape of the options line only; the options JSON and the code are checked by
/// [`parse_source`].
pub fn grammar() -> &'static str {
    SOURCE_GRAMMAR
}

/// Split an optional first-line `// @options: {...}` from the script.
///
/// Rejects empty input, invalid options, and an options line that is not the first line. Line
/// numbers are preserved because the options line becomes an empty line rather than being removed.
pub fn parse_source(input: &str) -> Result<ParsedSource, SourceError> {
    if trim(input).is_empty() {
        return Err(SourceError::new(
            "Expected JavaScript source text (non-empty). Provide JS only, optionally with a first line `// @options: {\"max_output_tokens\": 1000}`.",
        ));
    }
    let lines: Vec<&str> = input.split('\n').collect();
    // `trimStart().startsWith(PREFIX)` on every line but the first: the check that turns a silently
    // ignored timeout into an error.
    if let Some(index) = lines
        .iter()
        .enumerate()
        .find(|(index, line)| *index > 0 && trim_start(line).starts_with(OPTIONS_PREFIX))
        .map(|(index, _)| index)
    {
        return Err(SourceError::new(format!(
            "The {OPTIONS_PREFIX} line must be the first line of the input; found one on line {}",
            index + 1
        )));
    }
    let first_line = lines[0].strip_suffix('\r').unwrap_or(lines[0]);
    let trimmed = trim_start(first_line);
    let Some(directive) = trimmed.strip_prefix(OPTIONS_PREFIX) else {
        return Ok(ParsedSource {
            code: input.to_string(),
            options: SourceOptions::default(),
        });
    };
    // The code keeps the newline that ended the options line, so line 2 of the script is line 2.
    let code = match input.find('\n') {
        Some(index) => &input[index..],
        None => "",
    };
    if trim(code).is_empty() {
        return Err(SourceError::new(
            "The @options line must be followed by JavaScript source on subsequent lines",
        ));
    }
    Ok(ParsedSource {
        code: code.to_string(),
        options: parse_options(trim(directive))?,
    })
}

fn parse_options(directive: &str) -> Result<SourceOptions, SourceError> {
    if directive.is_empty() {
        return Err(SourceError::new(format!(
            "@options must be a JSON object with supported fields {SUPPORTED_FIELDS_TEXT}"
        )));
    }
    let value: serde_json::Value = serde_json::from_str(directive).map_err(|error| {
        // The original embeds the host JSON parser's message here, which is V8's text; the port's
        // comes from `serde_json` and therefore differs. Documented in the crate docs: the prefix,
        // which is the part that says what to fix, is identical.
        SourceError::new(format!(
            "@options must be valid JSON with supported fields {SUPPORTED_FIELDS_TEXT}: {error}"
        ))
    })?;
    let serde_json::Value::Object(fields) = &value else {
        return Err(SourceError::new(format!(
            "@options must be a JSON object with supported fields {SUPPORTED_FIELDS_TEXT}"
        )));
    };
    for key in fields.keys() {
        if key != "max_output_tokens" && key != "timeout_ms" {
            return Err(SourceError::new(format!(
                "@options only supports {SUPPORTED_FIELDS_TEXT}; got `{key}`"
            )));
        }
    }
    let mut options = SourceOptions::default();
    if let Some(value) = fields.get("max_output_tokens") {
        let Some(number) = safe_non_negative_integer(value) else {
            return Err(SourceError::new(
                "@options field `max_output_tokens` must be a non-negative safe integer",
            ));
        };
        options.max_output_tokens = Some(number);
    }
    if let Some(value) = fields.get("timeout_ms") {
        let Some(number) = safe_non_negative_integer(value) else {
            return Err(SourceError::new(format!(
                "@options field `timeout_ms` must be a positive integer up to {MAX_TIMEOUT_MS}"
            )));
        };
        if number == 0 || number > MAX_TIMEOUT_MS {
            return Err(SourceError::new(format!(
                "@options field `timeout_ms` must be a positive integer up to {MAX_TIMEOUT_MS}"
            )));
        }
        options.timeout_ms = Some(number);
    }
    Ok(options)
}

/// `Number.isSafeInteger(value) && value >= 0`, as a `u64`.
///
/// JSON numbers reach this as `f64` or `u64` depending on the literal, and a value like
/// `9007199254740993` must be rejected as unsafe rather than silently rounded.
fn safe_non_negative_integer(value: &serde_json::Value) -> Option<u64> {
    let as_float = match value {
        serde_json::Value::Number(number) => number.as_f64()?,
        _ => return None,
    };
    if !as_float.is_finite()
        || as_float < 0.0
        || as_float.fract() != 0.0
        || as_float > MAX_SAFE_INTEGER
    {
        return None;
    }
    Some(as_float as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_code_is_returned_unchanged() {
        let parsed = parse_source("text('hi')").expect("source");
        assert_eq!(parsed.code, "text('hi')");
        assert_eq!(parsed.options, SourceOptions::default());
        let commented = parse_source("// just a comment\nreturn 1").expect("source");
        assert_eq!(commented.code, "// just a comment\nreturn 1");
    }

    #[test]
    fn the_options_line_becomes_an_empty_line() {
        let parsed = parse_source("// @options: {\"timeout_ms\": 10}\nconst a = 1;\ntext(a)")
            .expect("source");
        assert_eq!(parsed.code, "\nconst a = 1;\ntext(a)");
        assert_eq!(parsed.options.timeout_ms, Some(10));
        assert_eq!(parsed.options.max_output_tokens, None);
    }

    #[test]
    fn only_the_first_line_is_an_options_line() {
        assert_eq!(
            parse_source("// @optionsx {}\ntext(1)")
                .expect("source")
                .options,
            SourceOptions::default()
        );
        assert_eq!(
            parse_source("text(\"// @options: {}\")")
                .expect("source")
                .options,
            SourceOptions::default()
        );
    }

    #[test]
    fn a_misplaced_options_line_is_rejected_with_its_line_number() {
        let error =
            parse_source("// count things\n// @options: {\"timeout_ms\": 1000}\nwhile (true) {}")
                .expect_err("misplaced");
        assert_eq!(
            error.message(),
            "The // @options: line must be the first line of the input; found one on line 2"
        );
    }

    #[test]
    fn empty_input_and_invalid_options_are_rejected() {
        let cases: [(&str, &str); 6] = [
            (
                "",
                "Expected JavaScript source text (non-empty). Provide JS only, optionally with a first line `// @options: {\"max_output_tokens\": 1000}`.",
            ),
            (
                "// @options:\ntext(1)",
                "@options must be a JSON object with supported fields `max_output_tokens` and `timeout_ms`",
            ),
            (
                "// @options: [1]\ntext(1)",
                "@options must be a JSON object with supported fields `max_output_tokens` and `timeout_ms`",
            ),
            (
                "// @options: {\"yield\": 1}\ntext(1)",
                "@options only supports `max_output_tokens` and `timeout_ms`; got `yield`",
            ),
            (
                "// @options: {\"timeout_ms\": 0}\ntext(1)",
                "@options field `timeout_ms` must be a positive integer up to 2147483647",
            ),
            (
                "// @options: {\"timeout_ms\": 1}",
                "The @options line must be followed by JavaScript source on subsequent lines",
            ),
        ];
        for (input, expected) in cases {
            let error = parse_source(input).expect_err(input);
            assert_eq!(error.message(), expected, "{input:?}");
        }
    }
}
