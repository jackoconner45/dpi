// Reading and writing JSON: the wire format both schemas and values arrive in.

use std::rc::Rc;

use crate::bigint::BigInt;
use crate::jsnum::{number_to_string, parse_number};
use crate::value::{Object, Value};

/// Why a document is not JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    /// Byte offset of the problem, and what was expected there.
    pub offset: usize,
    /// A description of the problem, for a caller that reports it.
    pub message: String,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} at byte {}", self.message, self.offset)
    }
}

impl std::error::Error for ParseError {}

/// Parses a JSON document.
///
/// Follows `JSON.parse`: `1e999` becomes `Infinity` (`f64`'s own overflow behaviour) and a repeated
/// key keeps its first position with the last value, which is what JavaScript's assignment does.
pub fn parse(text: &str) -> Result<Value, ParseError> {
    let mut parser = Parser {
        bytes: text.as_bytes(),
        text,
        offset: 0,
    };
    parser.skip_whitespace();
    let value = parser.value()?;
    parser.skip_whitespace();
    if parser.offset != parser.bytes.len() {
        return Err(parser.error("trailing characters"));
    }
    Ok(value)
}

struct Parser<'a> {
    bytes: &'a [u8],
    text: &'a str,
    offset: usize,
}

impl Parser<'_> {
    fn error(&self, message: &str) -> ParseError {
        ParseError {
            offset: self.offset,
            message: message.to_string(),
        }
    }

    fn skip_whitespace(&mut self) {
        while matches!(
            self.bytes.get(self.offset),
            Some(b' ' | b'\t' | b'\n' | b'\r')
        ) {
            self.offset += 1;
        }
    }

    fn value(&mut self) -> Result<Value, ParseError> {
        match self.bytes.get(self.offset) {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Value::String(self.string()?.into())),
            Some(b't') => self.literal("true", Value::Bool(true)),
            Some(b'f') => self.literal("false", Value::Bool(false)),
            Some(b'n') => self.literal("null", Value::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(self.error("expected a value")),
        }
    }

    fn literal(&mut self, text: &str, value: Value) -> Result<Value, ParseError> {
        if self.text[self.offset..].starts_with(text) {
            self.offset += text.len();
            Ok(value)
        } else {
            Err(self.error("expected a value"))
        }
    }

    fn number(&mut self) -> Result<Value, ParseError> {
        let start = self.offset;
        if self.bytes.get(self.offset) == Some(&b'-') {
            self.offset += 1;
        }
        // JSON's number grammar has no leading zero: `JSON.parse("01")` throws, so a `0` must be
        // the whole integer part rather than the start of a multi-digit one.
        if self.bytes.get(self.offset) == Some(&b'0') {
            self.offset += 1;
        } else {
            let digits = self.offset;
            while matches!(self.bytes.get(self.offset), Some(b'0'..=b'9')) {
                self.offset += 1;
            }
            if self.offset == digits {
                return Err(self.error("expected a number"));
            }
        }
        if self.bytes.get(self.offset) == Some(&b'.') {
            self.offset += 1;
            let digits = self.offset;
            while matches!(self.bytes.get(self.offset), Some(b'0'..=b'9')) {
                self.offset += 1;
            }
            if self.offset == digits {
                return Err(self.error("expected a digit after the point"));
            }
        }
        if matches!(self.bytes.get(self.offset), Some(b'e' | b'E')) {
            self.offset += 1;
            if matches!(self.bytes.get(self.offset), Some(b'+' | b'-')) {
                self.offset += 1;
            }
            let digits = self.offset;
            while matches!(self.bytes.get(self.offset), Some(b'0'..=b'9')) {
                self.offset += 1;
            }
            if self.offset == digits {
                return Err(self.error("expected an exponent digit"));
            }
        }
        let text = &self.text[start..self.offset];
        match parse_number(text) {
            Some(value) => Ok(Value::Number(value)),
            None => Err(self.error("expected a number")),
        }
    }

    fn string(&mut self) -> Result<String, ParseError> {
        // The opening quote.
        self.offset += 1;
        let mut out = String::new();
        loop {
            let start = self.offset;
            while let Some(&byte) = self.bytes.get(self.offset) {
                if byte == b'"' || byte == b'\\' || byte < 0x20 {
                    break;
                }
                self.offset += 1;
            }
            out.push_str(&self.text[start..self.offset]);
            match self.bytes.get(self.offset) {
                Some(b'"') => {
                    self.offset += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.offset += 1;
                    let escaped = *self
                        .bytes
                        .get(self.offset)
                        .ok_or_else(|| self.error("unterminated string"))?;
                    self.offset += 1;
                    match escaped {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => self.push_unicode_escape(&mut out)?,
                        _ => return Err(self.error("invalid escape")),
                    }
                }
                Some(_) => return Err(self.error("control character in string")),
                None => return Err(self.error("unterminated string")),
            }
        }
    }

    fn push_unicode_escape(&mut self, out: &mut String) -> Result<(), ParseError> {
        let first = self.hex4()?;
        // A high surrogate must be followed by its escaped low half; an unpaired one cannot be
        // represented in a Rust string, so it is replaced the way a lone surrogate displays.
        if (0xd800..0xdc00).contains(&first) {
            if self.text[self.offset..].starts_with("\\u") {
                let save = self.offset;
                self.offset += 2;
                let second = self.hex4()?;
                if (0xdc00..0xe000).contains(&second) {
                    let code = 0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00);
                    out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                    return Ok(());
                }
                self.offset = save;
            }
            out.push('\u{fffd}');
            return Ok(());
        }
        out.push(char::from_u32(first).unwrap_or('\u{fffd}'));
        Ok(())
    }

    fn hex4(&mut self) -> Result<u32, ParseError> {
        let mut value = 0u32;
        for _ in 0..4 {
            let byte = *self
                .bytes
                .get(self.offset)
                .ok_or_else(|| self.error("unterminated unicode escape"))?;
            let digit = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                b'A'..=b'F' => byte - b'A' + 10,
                _ => return Err(self.error("invalid unicode escape")),
            };
            value = value * 16 + u32::from(digit);
            self.offset += 1;
        }
        Ok(value)
    }

    fn array(&mut self) -> Result<Value, ParseError> {
        self.offset += 1;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.bytes.get(self.offset) == Some(&b']') {
            self.offset += 1;
            return Ok(Value::Array(Rc::new(items)));
        }
        loop {
            self.skip_whitespace();
            items.push(self.value()?);
            self.skip_whitespace();
            match self.bytes.get(self.offset) {
                Some(b',') => self.offset += 1,
                Some(b']') => {
                    self.offset += 1;
                    return Ok(Value::Array(Rc::new(items)));
                }
                _ => return Err(self.error("expected , or ]")),
            }
        }
    }

    fn object(&mut self) -> Result<Value, ParseError> {
        self.offset += 1;
        let mut object = Object::default();
        self.skip_whitespace();
        if self.bytes.get(self.offset) == Some(&b'}') {
            self.offset += 1;
            return Ok(Value::Object(Rc::new(object)));
        }
        loop {
            self.skip_whitespace();
            if self.bytes.get(self.offset) != Some(&b'"') {
                return Err(self.error("expected a key"));
            }
            let key = self.string()?;
            self.skip_whitespace();
            if self.bytes.get(self.offset) != Some(&b':') {
                return Err(self.error("expected :"));
            }
            self.offset += 1;
            self.skip_whitespace();
            let value = self.value()?;
            object.insert(Rc::from(key), value);
            self.skip_whitespace();
            match self.bytes.get(self.offset) {
                Some(b',') => self.offset += 1,
                Some(b'}') => {
                    self.offset += 1;
                    return Ok(Value::Object(Rc::new(object)));
                }
                _ => return Err(self.error("expected , or }")),
            }
        }
    }
}

/// `JSON.stringify(value)`: no whitespace, JavaScript property order, and `null` for a number that is
/// not finite.
///
/// The original prints `const`, `enum` and message values through `JSON.stringify`, so a message only
/// matches if this does too. `undefined`, `bigint` and bytes have no JSON form; the original's messages
/// print them as `undefined`, the bigint's digits with no suffix, and an object with numeric keys, so
/// those are what this writes for them.
pub fn stringify(value: &Value) -> String {
    let mut out = String::new();
    write_value(value, &mut out);
    out
}

fn write_value(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Undefined => out.push_str("undefined"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => {
            if number.is_finite() {
                out.push_str(&number_to_string(*number));
            } else {
                out.push_str("null");
            }
        }
        Value::BigInt(bigint) => out.push_str(&bigint.to_string()),
        Value::String(text) => write_string(text, out),
        Value::Bytes(bytes) => write_bytes(bytes, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_value(item, out);
            }
            out.push(']');
        }
        Value::Object(object) => {
            out.push('{');
            for (index, (key, item)) in object.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_string(key, out);
                out.push(':');
                write_value(item, out);
            }
            out.push('}');
        }
    }
}

// A `Uint8Array` has no JSON form; the original only ever shows one through `JSON.stringify`, which
// writes it as an object of index keys.
fn write_bytes(bytes: &[u8], out: &mut String) {
    out.push('{');
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push('"');
        out.push_str(&index.to_string());
        out.push_str("\":");
        out.push_str(&byte.to_string());
    }
    out.push('}');
}

fn write_string(text: &str, out: &mut String) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character if (character as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", character as u32));
            }
            character => out.push(character),
        }
    }
    out.push('"');
}

/// A bigint value.
pub fn bigint_value(value: BigInt) -> Value {
    Value::BigInt(Rc::new(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_json_kind() {
        let value = parse(r#"{"a":[1,-2.5e2,true,false,null,"x"]}"#).unwrap();
        assert!(value.is_object());
        let items = value.get("a").unwrap().items();
        assert!(matches!(items[1], Value::Number(n) if n == -250.0));
        assert_eq!(items.len(), 6);
    }

    #[test]
    fn treats_overflow_as_infinity_and_keeps_first_key_position() {
        let value = parse(r#"{"a":1,"b":2,"a":3}"#).unwrap();
        assert_eq!(stringify(&value), r#"{"a":3,"b":2}"#);
        let value = parse("1e999").unwrap();
        assert!(matches!(value, Value::Number(n) if n.is_infinite()));
    }

    #[test]
    fn decodes_escapes_including_pairs() {
        let value = parse(r#""\u00e9\ud83d\ude00\n""#).unwrap();
        assert!(value.items().is_empty());
        let Value::String(text) = value else {
            panic!("expected a string")
        };
        assert_eq!(&*text, "é😀\n");
    }

    #[test]
    fn writes_javascript_json() {
        assert_eq!(stringify(&Value::string("a\"\u{1}\n")), r#""a\"\u0001\n""#);
        let value = Value::object([("b", Value::number(1.0)), ("a", Value::Null)]);
        assert_eq!(stringify(&value), r#"{"b":1,"a":null}"#);
        assert_eq!(stringify(&Value::array([Value::number(1e21)])), "[1e+21]");
        assert_eq!(stringify(&Value::Number(f64::NAN)), "null");
    }

    #[test]
    fn rejects_malformed_documents() {
        for text in ["", "{", "[1,", "{\"a\"}", "tru", "01", "\"\\x\"", "1 2"] {
            assert!(parse(text).is_err(), "{text:?} should not parse");
        }
    }
}
