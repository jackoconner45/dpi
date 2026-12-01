// Reading JSON that a human edited: line comments and trailing commas.
//
// `utils/json.ts` strips `//` comments and trailing commas with two regular expressions, and both
// leave string literals untouched, so `{"url": "https://x"}` keeps its slashes. The port is a
// scanner rather than two expressions for the same reason the original is two passes: the first
// removes comments wherever they appear, and only then can a comma that a comment separated from
// its closing brace be recognised as trailing.
//
// Two details of the expressions are reproduced deliberately, because they decide output on input
// that is not valid JSON:
//
//   * A string literal is matched only when it closes. In `{"a": "x // y` the literal is
//     unterminated, so the `//` is a comment and is removed.
//   * `\\.` excludes line terminators, so a backslash before a newline inside a literal ends the
//     match. Backslashes are not special anywhere else.

use crate::text::is_js_whitespace;

/// Removes `//` line comments and trailing commas from JSON, leaving string literals untouched.
#[must_use]
pub fn strip_json_comments(input: &str) -> String {
    strip_trailing_commas(&strip_line_comments(input))
}

/// The first pass: drops every `//` comment that is not inside a closed string literal.
fn strip_line_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        let rest = &input[index..];
        if rest.starts_with('"') {
            if let Some(end) = string_literal_end(input, index) {
                out.push_str(&input[index..end]);
                index = end;
                continue;
            }
        } else if rest.starts_with("//") {
            index = rest.find('\n').map_or(input.len(), |offset| index + offset);
            continue;
        }
        let character = rest.chars().next().expect("the index is inside the input");
        out.push(character);
        index += character.len_utf8();
    }
    out
}

/// The second pass: drops a comma that only whitespace separates from `}` or `]`.
fn strip_trailing_commas(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        let rest = &input[index..];
        if rest.starts_with('"') {
            if let Some(end) = string_literal_end(input, index) {
                out.push_str(&input[index..end]);
                index = end;
                continue;
            }
        } else if rest.starts_with(',') {
            let mut after = index + 1;
            while let Some(character) = input[after..].chars().next() {
                if !is_js_whitespace(character) {
                    break;
                }
                after += character.len_utf8();
            }
            if matches!(input[after..].chars().next(), Some('}' | ']')) {
                out.push_str(&input[index + 1..after]);
                index = after;
                continue;
            }
        }
        let character = rest.chars().next().expect("the index is inside the input");
        out.push(character);
        index += character.len_utf8();
    }
    out
}

/// The end of the string literal starting at `start`, or `None` when it never closes.
///
/// `start` indexes a `"`. An escape consumes the following character whole, unless that character
/// is a line terminator: `.` does not match one, so the expression stops there.
fn string_literal_end(input: &str, start: usize) -> Option<usize> {
    let mut index = start + 1;
    while index < input.len() {
        let character = input[index..]
            .chars()
            .next()
            .expect("index is inside input");
        match character {
            '"' => return Some(index + 1),
            '\\' => {
                let escaped = input[index + 1..].chars().next()?;
                if is_js_line_terminator(escaped) {
                    return None;
                }
                index += 1 + escaped.len_utf8();
            }
            other => index += other.len_utf8(),
        }
    }
    None
}

/// Whether a character is a JavaScript line terminator, which `.` and `$` do not match.
fn is_js_line_terminator(character: char) -> bool {
    matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}
