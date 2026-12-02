// The YAML subset a frontmatter block uses, from npm `yaml` at 2.9.0.
//
// `utils/frontmatter.ts` parses its block with the `yaml` package's `parse`, which is a complete YAML
// 1.2 reader: anchors, tags, multi-document streams, merge keys and every scalar style. Frontmatter
// is a small, flat thing - a block mapping whose entries are scalars, block scalars or short flow
// collections - and no ported caller reads anything else out of it:
//
//   * `core/skills.ts` reads `name`, `description` and `disable-model-invocation`;
//   * `core/prompt-templates.ts` reads `description` and `argument-hint`;
//   * a subagent's `.md` reads `name`, `description`, `tools` and `model`.
//
// So this module is that subset, and it *refuses* what it does not model rather than guessing: an
// anchor, a tag, a document marker past the first line or an unparsable flow collection is an error,
// because a caller that received a silently wrong object would be worse off than one told its file is
// out of scope. The subset covers block mappings, block sequences, both block scalar styles, flow
// sequences and maps on one line, quoted and plain scalars, and comments.
//
// Scalars resolve the way YAML 1.2 core does, which is what `yaml`'s `parse` does by default:
// `true`/`false`, `null`/`~`, and a number when the text is written as one. `yes`/`no` stay strings,
// because YAML 1.2 dropped the 1.1 booleans.

use dpi_ai_core::{JsonObject, JsonValue};

/// The lowest gap between a parent key and its block, which keeps a stray indent from parsing.
const MAX_INDENT: usize = 64;

/// Why a document is not in the subset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct YamlError {
    /// A plain sentence naming what failed, with the 1-based line when there is one.
    pub message: String,
}

impl YamlError {
    /// An error at `line`, counting from 1.
    fn at(line: usize, message: impl Into<String>) -> Self {
        Self {
            message: format!("{} at line {line}", message.into()),
        }
    }
}

impl std::fmt::Display for YamlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for YamlError {}

/// `parse`: one YAML document as a [`JsonValue`].
///
/// An empty document is `null`, which is what `parse("")` answers - and why `parseFrontmatter`'s
/// `parsed ?? {}` has a case at all.
pub fn parse_yaml(text: &str) -> Result<JsonValue, YamlError> {
    let lines = text.lines().map(str::to_owned).collect::<Vec<_>>();
    let mut cursor = Cursor {
        lines,
        index: 0,
        line_count: text.lines().count(),
    };
    cursor.skip_blank_and_comments();
    if cursor.index >= cursor.lines.len() {
        return Ok(JsonValue::Null);
    }
    if cursor
        .peek()
        .is_some_and(|line| line.trim_start().starts_with("---"))
    {
        return Err(cursor.error("a document marker is not frontmatter"));
    }
    let indent = cursor.indent_of_current();
    if indent > MAX_INDENT {
        return Err(cursor.error("the document is indented too far"));
    }
    let value = cursor.parse_block(indent)?;
    cursor.skip_blank_and_comments();
    if cursor.index < cursor.lines.len() {
        return Err(cursor.error("unexpected content after the document"));
    }
    Ok(value)
}

/// The parse position and the lines it walks.
struct Cursor {
    lines: Vec<String>,
    index: usize,
    line_count: usize,
}

impl Cursor {
    /// The current line, if any.
    fn peek(&self) -> Option<&String> {
        self.lines.get(self.index)
    }

    /// An error pointing at the current line.
    fn error(&self, message: impl Into<String>) -> YamlError {
        // The 1-based line the reader is looking at.
        YamlError::at((self.index + 1).min(self.line_count.max(1)), message)
    }

    /// Advances past blank lines and full-line comments.
    fn skip_blank_and_comments(&mut self) {
        while let Some(line) = self.peek() {
            let trimmed = line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                self.index += 1;
            } else {
                break;
            }
        }
    }

    /// The indentation of the current line.
    fn indent_of_current(&self) -> usize {
        self.peek().map(|line| indent_of(line)).unwrap_or(0)
    }

    /// Parses the block starting at `indent`, whose first line is the current one.
    fn parse_block(&mut self, indent: usize) -> Result<JsonValue, YamlError> {
        if is_sequence_entry(
            self.peek()
                .map(|line| line.get(indent..).unwrap_or_default())
                .unwrap_or_default(),
        ) {
            self.parse_sequence(indent)
        } else {
            self.parse_mapping(indent)
        }
    }

    /// Parses `- item` entries at `indent`, and the block each entry may own.
    fn parse_sequence(&mut self, indent: usize) -> Result<JsonValue, YamlError> {
        let mut items = Vec::new();
        loop {
            self.skip_blank_and_comments();
            let Some(line) = self.peek() else { break };
            let current = indent_of(line);
            if current < indent {
                break;
            }
            if current > indent {
                return Err(self.error("unexpected indentation inside a sequence"));
            }
            let body = line.get(indent..).unwrap_or_default().to_owned();
            if !is_sequence_entry(&body) {
                break;
            }
            let rest = body
                .strip_prefix('-')
                .unwrap_or(&body)
                .trim_start()
                .to_owned();
            if rest.is_empty() {
                // The entry is the block below it, or `null` when there is none.
                let saved = self.index;
                self.index += 1;
                self.skip_blank_and_comments();
                let next_indent = self.indent_of_current();
                if self.index >= self.lines.len() || next_indent <= indent {
                    self.index = saved + 1;
                    items.push(JsonValue::Null);
                } else {
                    items.push(self.parse_block(next_indent)?);
                }
                continue;
            }
            // `- key: value` and `- - item` both continue as a block whose indent is two columns
            // past the dash. Rewriting the dash line into that shape means the block parsers see one
            // layout instead of two, so the entry rules live in `parse_mapping`/`parse_sequence` only.
            let continues_block = is_sequence_entry(&rest) || split_key(&rest).is_some();
            if continues_block {
                self.lines[self.index] = format!("{}{rest}", " ".repeat(indent + 2));
                items.push(self.parse_block(indent + 2)?);
            } else {
                let (value, consumed_to) = self.parse_inline_value(&rest)?;
                self.index = consumed_to;
                items.push(value);
            }
        }
        Ok(JsonValue::Array(items))
    }

    /// Parses `key: value` entries at `indent`.
    fn parse_mapping(&mut self, indent: usize) -> Result<JsonValue, YamlError> {
        let mut object = JsonObject::new();
        let mut seen: Vec<String> = Vec::new();
        loop {
            self.skip_blank_and_comments();
            let Some(line) = self.peek() else { break };
            let current = line.len() - line.trim_start_matches(' ').len();
            if current < indent {
                break;
            }
            if current > indent {
                return Err(self.error("unexpected indentation inside a mapping"));
            }
            let body = line.get(indent..).unwrap_or_default().to_owned();
            if is_sequence_entry(&body) {
                break;
            }
            let Some((key, rest)) = split_key(&body) else {
                return Err(self.error("expected `key: value`"));
            };
            if seen.iter().any(|existing| existing == &key) {
                return Err(self.error("map keys must be unique"));
            }
            seen.push(key.clone());

            let rest = strip_comment(rest).trim().to_owned();
            if rest.is_empty() {
                // A nested block, or `null` for a key with nothing under it.
                let saved = self.index;
                self.index += 1;
                self.skip_blank_and_comments();
                let next_indent = self.indent_of_current();
                if self.index >= self.lines.len() || next_indent <= indent {
                    self.index = saved + 1;
                    object.insert(key, JsonValue::Null);
                } else {
                    let nested = self.parse_block(next_indent)?;
                    object.insert(key, nested);
                }
                continue;
            }
            // A plain (unquoted) value may not contain `: `: YAML reads that as a nested mapping in a
            // compact position, and the `yaml` package this module ports *throws* on it
            // ("Nested mappings are not allowed in compact mappings"). Accepting it would make a file
            // the original refuses - and therefore a skill or prompt template it skips - look valid
            // here, which is the one thing a port must not do: the two would load different file sets.
            if is_plain_scalar(&rest) && contains_mapping_colon(&rest) {
                return Err(self.error("Nested mappings are not allowed in compact mappings"));
            }
            if is_block_scalar(&rest) {
                let scalar = self.parse_block_scalar(indent, &rest)?;
                object.insert(key, scalar);
                continue;
            }
            let (value, consumed_to) = self.parse_inline_value(&rest)?;
            self.index = consumed_to;
            object.insert(key, value);
        }
        Ok(JsonValue::Object(object))
    }

    /// Parses a `|`/`>` block scalar whose header is `rest` and which belongs to `indent`.
    fn parse_block_scalar(&mut self, indent: usize, header: &str) -> Result<JsonValue, YamlError> {
        let style = header.chars().next().unwrap_or('|');
        let chomping = header.get(1..).unwrap_or_default().trim();
        self.index += 1;

        // A blank line before the body is part of the scalar, so the body's indent is the first
        // non-blank line's; with no such line the scalar is empty.
        let mut first = self.index;
        while first < self.lines.len() && self.lines[first].trim().is_empty() {
            first += 1;
        }
        let Some(body_indent) = self.lines.get(first).map(|line| indent_of(line)) else {
            return Ok(JsonValue::String(String::new()));
        };
        if body_indent <= indent {
            return Ok(JsonValue::String(String::new()));
        }

        let mut collected: Vec<String> = Vec::new();
        while let Some(line) = self.peek() {
            if line.trim().is_empty() {
                collected.push(String::new());
                self.index += 1;
                continue;
            }
            if indent_of(line) <= indent {
                break;
            }
            // Every body line is at least `body_indent` deep; a deeper one keeps its own extra
            // indentation, which a literal scalar preserves.
            let content = line.get(body_indent.min(line.len())..).unwrap_or_default();
            collected.push(content.to_owned());
            self.index += 1;
        }
        // Blank lines after the body separate it from the next key; clip and strip drop them.
        while collected.last().is_some_and(|line| line.is_empty()) {
            collected.pop();
        }

        let text = match style {
            '>' => fold_lines(&collected),
            _ => collected.join("\n"),
        };
        let chomped = match chomping {
            "-" => text,
            "+" => format!("{text}\n"),
            _ if text.is_empty() => text,
            _ => format!("{text}\n"),
        };
        Ok(JsonValue::String(chomped))
    }

    /// Parses a value that starts and ends on the current line, returning it and the next index.
    fn parse_inline_value(&self, text: &str) -> Result<(JsonValue, usize), YamlError> {
        let text = strip_comment(text).trim();
        let value = parse_flow_or_scalar(text).map_err(|message| self.error(message))?;
        Ok((value, self.index + 1))
    }
}

/// Whether `body` is a sequence entry: `-` alone or `- `.
fn is_sequence_entry(body: &str) -> bool {
    body == "-" || body.starts_with("- ")
}

/// The number of leading spaces on a line.
fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// Splits `key: value` at the first mapping colon outside quotes, returning the key and the rest.
fn split_key(body: &str) -> Option<(String, &str)> {
    let mut quote: Option<char> = None;
    let bytes = body.as_bytes();
    for (index, character) in body.char_indices() {
        match (character, quote) {
            ('"' | '\'', None) => quote = Some(character),
            (other, Some(open)) if other == open => quote = None,
            (':', None) => {
                let after = bytes.get(index + 1).copied();
                let terminates = match after {
                    None => true,
                    Some(byte) => byte == b' ' || byte == b'\t',
                };
                if !terminates {
                    continue;
                }
                let key = body.get(..index).unwrap_or_default().trim();
                let key = unquote_key(key)?;
                return Some((key, body.get(index + 1..).unwrap_or_default()));
            }
            _ => {}
        }
    }
    None
}

/// Whether a value is written as a plain scalar rather than quoted or as a flow collection.
fn is_plain_scalar(value: &str) -> bool {
    !value.starts_with('"')
        && !value.starts_with('\'')
        && !value.starts_with('[')
        && !value.starts_with('{')
        && !value.starts_with('|')
        && !value.starts_with('>')
        && !value.starts_with('&')
        && !value.starts_with('*')
}

/// Whether a plain scalar carries a `: ` (or a trailing `:`), which YAML rejects in that position.
fn contains_mapping_colon(value: &str) -> bool {
    let bytes = value.as_bytes();
    for (index, character) in value.char_indices() {
        if character != ':' {
            continue;
        }
        let after = bytes.get(index + 1).copied();
        if after.is_none() || after == Some(b' ') || after == Some(b'\t') {
            return true;
        }
    }
    false
}

/// A key's own quoting: `"a b"` and `'a b'` both name `a b`.
fn unquote_key(key: &str) -> Option<String> {
    match parse_quoted(key).ok()? {
        Some(value) => Some(value),
        None => Some(key.to_owned()),
    }
}

/// Strips a trailing `#` comment that is outside quotes.
fn strip_comment(text: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut previous: Option<char> = None;
    for (index, character) in text.char_indices() {
        match (character, quote) {
            ('"' | '\'', None) => quote = Some(character),
            (other, Some(open)) if other == open => quote = None,
            ('#', None) if previous.is_none_or(|value| value.is_whitespace()) => {
                return text.get(..index).unwrap_or_default();
            }
            _ => {}
        }
        previous = Some(character);
    }
    text
}

/// Whether a mapping value is a block scalar header: `|`, `>`, or one of them with chomping.
fn is_block_scalar(text: &str) -> bool {
    let mut characters = text.chars();
    match characters.next() {
        Some('|' | '>') => {}
        _ => return false,
    }
    // The rest may only be the chomping and indentation indicators: `-`, `+`, and a digit.
    characters.all(|character| character == '-' || character == '+' || character.is_ascii_digit())
}

/// Folds a `>` block's lines: runs of lines become one, a blank line becomes a newline.
fn fold_lines(lines: &[String]) -> String {
    let mut folded = String::new();
    let mut pending_break = false;
    for line in lines {
        if line.is_empty() {
            pending_break = true;
            continue;
        }
        if !folded.is_empty() {
            folded.push(if pending_break { '\n' } else { ' ' });
        }
        pending_break = false;
        folded.push_str(line);
    }
    folded
}

/// Parses a single-line flow collection or scalar.
fn parse_flow_or_scalar(text: &str) -> Result<JsonValue, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(JsonValue::Null);
    }
    if let Some(quoted) = parse_quoted(text)? {
        return Ok(JsonValue::String(quoted));
    }
    if let Some(rest) = text.strip_prefix('[') {
        let (items, tail) = parse_flow_sequence(rest)?;
        if !tail.trim().is_empty() {
            return Err("unexpected content after a flow sequence".to_owned());
        }
        return Ok(JsonValue::Array(items));
    }
    if let Some(rest) = text.strip_prefix('{') {
        let (object, tail) = parse_flow_mapping(rest)?;
        if !tail.trim().is_empty() {
            return Err("unexpected content after a flow mapping".to_owned());
        }
        return Ok(JsonValue::Object(object));
    }
    if text.starts_with('&') || text.starts_with('*') || text.starts_with('!') {
        return Err(format!("anchors and tags are not frontmatter: `{text}`"));
    }
    Ok(resolve_plain_scalar(text))
}

/// Parses a quoted scalar, or `None` when the text is not quoted.
///
/// A quoted scalar must use its whole text, which is what keeps `'a' b` an error rather than the key
/// `a`.
fn parse_quoted(text: &str) -> Result<Option<String>, String> {
    let Some(open) = text.chars().next() else {
        return Ok(None);
    };
    if open != '"' && open != '\'' {
        return Ok(None);
    }
    let mut out = String::new();
    let mut characters = text.char_indices().skip(1);
    while let Some((index, character)) = characters.next() {
        if character == open {
            if open == '\''
                && text
                    .get(index + 1..)
                    .is_some_and(|rest| rest.starts_with('\''))
            {
                // `''` is an escaped quote in a single-quoted scalar.
                out.push('\'');
                characters.next();
                continue;
            }
            let tail = text.get(index + 1..).unwrap_or_default();
            if !tail.trim().is_empty() {
                return Err("unexpected content after a quoted scalar".to_owned());
            }
            return Ok(Some(out));
        }
        if open == '"' && character == '\\' {
            let Some((_, escaped)) = characters.next() else {
                return Err("a double-quoted scalar ends in an escape".to_owned());
            };
            match escaped {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                '0' => out.push('\0'),
                '/' => out.push('/'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            continue;
        }
        out.push(character);
    }
    Err("a quoted scalar is not closed".to_owned())
}

/// Parses a flow sequence's body (after `[`), returning the items and the text after `]`.
fn parse_flow_sequence(text: &str) -> Result<(Vec<JsonValue>, &str), String> {
    let mut items = Vec::new();
    let mut rest = text;
    loop {
        let trimmed = rest.trim_start();
        if let Some(after) = trimmed.strip_prefix(']') {
            return Ok((items, after));
        }
        if trimmed.is_empty() {
            return Err("a flow sequence is not closed".to_owned());
        }
        let (token, after) = take_flow_token(trimmed)?;
        items.push(parse_flow_or_scalar(token)?);
        let trimmed = after.trim_start();
        if let Some(after) = trimmed.strip_prefix(',') {
            rest = after;
        } else if trimmed.starts_with(']') {
            rest = trimmed;
        } else {
            return Err("a flow sequence needs `,` or `]`".to_owned());
        }
    }
}

/// Parses a flow mapping's body (after `{`), returning the object and the text after `}`.
fn parse_flow_mapping(text: &str) -> Result<(JsonObject, &str), String> {
    let mut object = JsonObject::new();
    let mut rest = text;
    loop {
        let trimmed = rest.trim_start();
        if let Some(after) = trimmed.strip_prefix('}') {
            return Ok((object, after));
        }
        if trimmed.is_empty() {
            return Err("a flow mapping is not closed".to_owned());
        }
        let (token, after) = take_flow_token(trimmed)?;
        let token = token.trim();
        let Some(colon) = find_flow_colon(token) else {
            return Err("a flow mapping needs `key: value`".to_owned());
        };
        let key = token.get(..colon).unwrap_or_default().trim();
        let key = unquote_key(key).ok_or_else(|| format!("a flow key is malformed: `{key}`"))?;
        if object.contains_key(&key) {
            return Err("map keys must be unique".to_owned());
        }
        let value = parse_flow_or_scalar(token.get(colon + 1..).unwrap_or_default())?;
        object.insert(key, value);
        let trimmed = after.trim_start();
        if let Some(after) = trimmed.strip_prefix(',') {
            rest = after;
        } else if trimmed.starts_with('}') {
            rest = trimmed;
        } else {
            return Err("a flow mapping needs `,` or `}`".to_owned());
        }
    }
}

/// Takes one flow token: up to the next `,` `]` `}` at the same nesting depth, or the whole text.
fn take_flow_token(text: &str) -> Result<(&str, &str), String> {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for (index, character) in text.char_indices() {
        match (character, quote) {
            ('"', None) => quote = Some('"'),
            ('\'', None) => quote = Some('\''),
            (other, Some(open)) if other == open => quote = None,
            ('[' | '{', None) => depth += 1,
            (']' | '}', None) if depth > 0 => depth -= 1,
            (',' | ']' | '}', None) if depth == 0 => {
                return Ok((
                    text.get(..index).unwrap_or_default(),
                    text.get(index..).unwrap_or_default(),
                ));
            }
            _ => {}
        }
    }
    Ok((text, ""))
}

/// The mapping colon inside a flow token, which may follow `]` or `}` without a space.
fn find_flow_colon(token: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut depth = 0i32;
    for (index, character) in token.char_indices() {
        match (character, quote) {
            ('"', None) => quote = Some('"'),
            ('\'', None) => quote = Some('\''),
            (other, Some(open)) if other == open => quote = None,
            ('[' | '{', None) => depth += 1,
            (']' | '}', None) if depth > 0 => depth -= 1,
            (':', None) if depth == 0 => return Some(index),
            _ => {}
        }
    }
    None
}

/// A plain scalar's value under YAML 1.2's core schema.
fn resolve_plain_scalar(text: &str) -> JsonValue {
    match text {
        "null" | "~" | "Null" | "NULL" => JsonValue::Null,
        "true" | "True" | "TRUE" => JsonValue::Bool(true),
        "false" | "False" | "FALSE" => JsonValue::Bool(false),
        _ => match parse_number(text) {
            Some(number) => JsonValue::Number(dpi_ai_core::JsNumber::new(number)),
            None => JsonValue::String(text.to_owned()),
        },
    }
}

/// A number written as YAML's core schema reads one, or `None` when the text is a string.
fn parse_number(text: &str) -> Option<f64> {
    if text.is_empty() {
        return None;
    }
    if let Some(hex) = text.strip_prefix("0x") {
        return i64::from_str_radix(hex, 16).ok().map(|value| value as f64);
    }
    if let Some(octal) = text.strip_prefix("0o") {
        return i64::from_str_radix(octal, 8).ok().map(|value| value as f64);
    }
    // A leading `+` or a `.`/`e` is all Rust's parser needs; `1_000` and `1,000` are not numbers.
    if text.contains('_') || text.contains(',') {
        return None;
    }
    let normalized = text.strip_prefix('+').unwrap_or(text);
    normalized
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() || text.contains("inf"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flat_mapping_keeps_its_keys_and_types() {
        let value = parse_yaml("name: valid-skill\ndescription: A description.").unwrap();
        let object = value.as_object().expect("a mapping");
        assert_eq!(
            object.get("name").and_then(JsonValue::as_str),
            Some("valid-skill")
        );
        assert_eq!(
            object.get("description").and_then(JsonValue::as_str),
            Some("A description.")
        );
    }

    #[test]
    fn core_scalars_resolve_like_yaml_1_2() {
        let value = parse_yaml("a: true\nb: null\nc: 42\nd: 1.5\ne: yes\nf: 2025-01-01").unwrap();
        let object = value.as_object().expect("a mapping");
        assert_eq!(object.get("a"), Some(&JsonValue::Bool(true)));
        assert_eq!(object.get("b"), Some(&JsonValue::Null));
        assert_eq!(
            object
                .get("c")
                .and_then(JsonValue::as_number)
                .map(|n| n.get()),
            Some(42.0)
        );
        assert_eq!(
            object.get("e").and_then(JsonValue::as_str),
            Some("yes"),
            "YAML 1.2 does not read `yes` as a boolean"
        );
        assert_eq!(
            object.get("f").and_then(JsonValue::as_str),
            Some("2025-01-01")
        );
    }

    #[test]
    fn a_literal_block_scalar_keeps_its_newlines() {
        let value = parse_yaml("d: |\n  one\n  two\n").unwrap();
        assert_eq!(
            value
                .as_object()
                .and_then(|object| object.get("d"))
                .and_then(JsonValue::as_str),
            Some("one\ntwo\n")
        );
    }

    #[test]
    fn a_stripped_block_scalar_drops_the_trailing_newline() {
        let value = parse_yaml("d: |-\n  one\n").unwrap();
        assert_eq!(
            value
                .as_object()
                .and_then(|object| object.get("d"))
                .and_then(JsonValue::as_str),
            Some("one")
        );
    }

    #[test]
    fn comments_and_blank_lines_are_skipped() {
        let value = parse_yaml("# leading\na: 1 # trailing\n\nb: 2\n").unwrap();
        let object = value.as_object().expect("a mapping");
        assert_eq!(object.keys().collect::<Vec<_>>(), vec!["a", "b"]);
    }

    #[test]
    fn an_unclosed_flow_sequence_is_an_error() {
        let error = parse_yaml("description: [unclosed bracket").unwrap_err();
        assert!(error.message.contains("flow sequence"), "{}", error.message);
        assert!(error.message.contains("line 1"), "{}", error.message);
    }

    #[test]
    fn a_duplicate_key_is_an_error() {
        assert!(parse_yaml("a: 1\na: 2").is_err());
    }

    #[test]
    fn an_empty_document_is_null() {
        assert_eq!(parse_yaml("").unwrap(), JsonValue::Null);
        assert_eq!(parse_yaml("# only a comment\n").unwrap(), JsonValue::Null);
    }

    #[test]
    fn a_nested_mapping_and_sequence_parse() {
        let value = parse_yaml("nested:\n  inner: x\nlist:\n  - a\n  - b\n").unwrap();
        let object = value.as_object().expect("a mapping");
        assert_eq!(
            object
                .get("nested")
                .and_then(JsonValue::as_object)
                .and_then(|inner| inner.get("inner"))
                .and_then(JsonValue::as_str),
            Some("x")
        );
        assert_eq!(
            object
                .get("list")
                .and_then(JsonValue::as_array)
                .map(<[JsonValue]>::len),
            Some(2)
        );
    }

    #[test]
    fn a_flow_sequence_on_one_line_parses() {
        let value = parse_yaml("tools: [read, grep, \"find\"]").unwrap();
        assert_eq!(
            value
                .as_object()
                .and_then(|object| object.get("tools"))
                .and_then(JsonValue::as_array)
                .map(|items| items
                    .iter()
                    .filter_map(JsonValue::as_str)
                    .collect::<Vec<_>>()),
            Some(vec!["read", "grep", "find"])
        );
    }
}
