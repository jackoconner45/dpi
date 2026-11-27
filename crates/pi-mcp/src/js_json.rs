// JSON as JavaScript writes it: an object is an ordered list of fields, not a map.
//
// This exists because of one requirement: an MCP envelope must serialize the way the original's
// object literals do. `{ jsonrpc, id, method, params }` is written in exactly that order by
// `JSON.stringify`, and a server on the other end of a pipe sees those bytes. `serde_json`'s `Map`
// is a `BTreeMap` in this workspace, so building a `Value` and serializing it would sort the keys -
// the envelope would become `{"id":…,"jsonrpc":…,"method":…}`. (The `preserve_order` feature would
// fix that, but a feature belongs to the whole build: enabling it turns on ordered maps for every
// crate, which changes the byte-for-byte fixtures another crate depends on.)
//
// So wire messages are built as [`Json`], whose `Object` keeps insertion order, and are written by
// `Json::to_string`. Everything that reads JSON - a parsed `params`, a server's result - stays a
// `serde_json::Value`, and [`Json::from_value`] converts on the way out.
//
// Two number rules matter as well: `1.0` prints as `1`, and magnitudes outside `[1e-6, 1e21)` print
// in exponent form with JavaScript's spelling (`1e+21`, `1e-7`).

use serde_json::{Map, Value};

/// A JSON value that remembers the order its object's fields were declared in.
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    /// A string value.
    pub fn string(text: impl Into<String>) -> Self {
        Self::String(text.into())
    }

    /// An object from `(name, value)` pairs, in the order given.
    pub fn object<const N: usize>(fields: [(&str, Json); N]) -> Self {
        Self::Object(
            fields
                .into_iter()
                .map(|(name, value)| (name.to_string(), value))
                .collect(),
        )
    }

    /// The value of a `serde_json` value, with objects in the order the map iterates them.
    pub fn from_value(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(flag) => Self::Bool(*flag),
            Value::Number(number) => match (number.as_i64(), number.as_f64()) {
                (Some(integer), _) => Self::Int(integer),
                (None, Some(float)) => number_json(float),
                (None, None) => Self::Null,
            },
            Value::String(text) => Self::String(text.clone()),
            Value::Array(items) => Self::Array(items.iter().map(Self::from_value).collect()),
            Value::Object(object) => Self::Object(
                object
                    .iter()
                    .map(|(name, value)| (name.clone(), Self::from_value(value)))
                    .collect(),
            ),
        }
    }

    /// The value of an `Option<&Value>`, or `null`.
    pub fn from_value_opt(value: Option<&Value>) -> Self {
        value.map_or(Self::Null, Self::from_value)
    }

    /// Parse JSON text, keeping each object's field order. A caller that receives a message's text
    /// and must pass it on unchanged (a proxy, a recorded replay) needs this; `serde_json` would sort
    /// the fields.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut parser = Parser {
            bytes: text.as_bytes(),
            at: 0,
            text,
        };
        parser.skip_whitespace();
        let value = parser.value()?;
        parser.skip_whitespace();
        if parser.at != parser.bytes.len() {
            return Err(format!("trailing text at byte {}", parser.at));
        }
        Ok(value)
    }

    /// This value as a `serde_json` value, with objects in a map (which sorts its keys here).
    pub fn to_value(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Bool(flag) => Value::Bool(*flag),
            Self::Int(integer) => Value::from(*integer),
            Self::Float(float) => number_value(*float),
            Self::String(text) => Value::String(text.clone()),
            Self::Array(items) => Value::Array(items.iter().map(Self::to_value).collect()),
            Self::Object(fields) => {
                let mut object = Map::new();
                for (name, value) in fields {
                    object.insert(name.clone(), value.to_value());
                }
                Value::Object(object)
            }
        }
    }

    /// This value as compact JSON, which is what goes on the wire.
    ///
    /// Deliberately not `Display`: the original calls `JSON.stringify`, and a caller comparing wire
    /// bytes wants the compact form, not whatever a `{:?}` in a log happens to print.
    #[allow(clippy::inherent_to_string)]
    pub fn to_string(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, None, 0);
        out
    }

    /// This value as JSON indented by `indent` spaces per level, which is what a model reads.
    pub fn to_pretty(&self, indent: usize) -> String {
        let mut out = String::new();
        self.write(&mut out, Some(indent), 0);
        out
    }

    fn write(&self, out: &mut String, indent: Option<usize>, depth: usize) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(true) => out.push_str("true"),
            Self::Bool(false) => out.push_str("false"),
            Self::Int(integer) => out.push_str(&integer.to_string()),
            Self::Float(float) => out.push_str(&js_number_to_string(*float)),
            Self::String(text) => write_string(out, text),
            Self::Array(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    newline(out, indent, depth + 1);
                    item.write(out, indent, depth + 1);
                }
                newline(out, indent, depth);
                out.push(']');
            }
            Self::Object(fields) => {
                if fields.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push('{');
                for (index, (name, value)) in fields.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    newline(out, indent, depth + 1);
                    write_string(out, name);
                    out.push(':');
                    if indent.is_some() {
                        out.push(' ');
                    }
                    value.write(out, indent, depth + 1);
                }
                newline(out, indent, depth);
                out.push('}');
            }
        }
    }
}

/// A recursive-descent JSON parser that keeps object field order. It accepts exactly what
/// `JSON.parse` does for the grammar, and reports a byte offset for anything else.
struct Parser<'a> {
    bytes: &'a [u8],
    at: usize,
    text: &'a str,
}

impl Parser<'_> {
    fn skip_whitespace(&mut self) {
        while self
            .bytes
            .get(self.at)
            .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
        {
            self.at += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn expect(&mut self, byte: u8) -> Result<(), String> {
        if self.peek() == Some(byte) {
            self.at += 1;
            Ok(())
        } else {
            Err(format!("expected {:?} at byte {}", byte as char, self.at))
        }
    }

    fn literal(&mut self, word: &str, value: Json) -> Result<Json, String> {
        if self.bytes[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            Ok(value)
        } else {
            Err(format!("unexpected text at byte {}", self.at))
        }
    }

    fn value(&mut self) -> Result<Json, String> {
        match self.peek() {
            Some(b'n') => self.literal("null", Json::Null),
            Some(b't') => self.literal("true", Json::Bool(true)),
            Some(b'f') => self.literal("false", Json::Bool(false)),
            Some(b'"') => self.string().map(Json::String),
            Some(b'[') => self.array(),
            Some(b'{') => self.object(),
            Some(byte) if byte == b'-' || byte.is_ascii_digit() => self.number(),
            _ => Err(format!("unexpected value at byte {}", self.at)),
        }
    }

    fn array(&mut self) -> Result<Json, String> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Ok(Json::Array(items));
        }
        loop {
            self.skip_whitespace();
            items.push(self.value()?);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b']') => {
                    self.at += 1;
                    return Ok(Json::Array(items));
                }
                _ => return Err(format!("expected ',' or ']' at byte {}", self.at)),
            }
        }
    }

    fn object(&mut self) -> Result<Json, String> {
        self.expect(b'{')?;
        let mut fields = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(Json::Object(fields));
        }
        loop {
            self.skip_whitespace();
            let name = self.string()?;
            self.skip_whitespace();
            self.expect(b':')?;
            self.skip_whitespace();
            let value = self.value()?;
            fields.push((name, value));
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b'}') => {
                    self.at += 1;
                    return Ok(Json::Object(fields));
                }
                _ => return Err(format!("expected ',' or '}}' at byte {}", self.at)),
            }
        }
    }

    fn string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            // A run of plain UTF-8 is copied in one go, so a long string costs one pass.
            let start = self.at;
            while self
                .peek()
                .is_some_and(|byte| byte != b'"' && byte != b'\\' && byte >= 0x20)
            {
                self.at += 1;
            }
            if self.at > start {
                out.push_str(&self.text[start..self.at]);
            }
            match self.peek() {
                Some(b'"') => {
                    self.at += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.at += 1;
                    let escape = self.peek().ok_or("unterminated escape")?;
                    self.at += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.hex4()?;
                            // A surrogate pair is two escapes; anything unpaired is kept as itself,
                            // which is what a lenient reader does with a lone surrogate.
                            let character = char::from_u32(u32::from(code)).unwrap_or('\u{fffd}');
                            out.push(character);
                        }
                        _ => return Err(format!("invalid escape at byte {}", self.at)),
                    }
                }
                Some(_) => return Err(format!("control character in string at byte {}", self.at)),
                None => return Err("unterminated string".to_string()),
            }
        }
    }

    fn hex4(&mut self) -> Result<u16, String> {
        if self.at + 4 > self.bytes.len() {
            return Err("truncated \\u escape".to_string());
        }
        let digits = &self.text[self.at..self.at + 4];
        self.at += 4;
        u16::from_str_radix(digits, 16).map_err(|_| format!("invalid \\u escape {digits:?}"))
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        while self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
            self.at += 1;
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.at += 1;
            while self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
                self.at += 1;
            }
        }
        if self.peek().is_some_and(|byte| byte == b'e' || byte == b'E') {
            is_float = true;
            self.at += 1;
            if self.peek().is_some_and(|byte| byte == b'+' || byte == b'-') {
                self.at += 1;
            }
            while self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
                self.at += 1;
            }
        }
        let text = &self.text[start..self.at];
        if text.is_empty() || text == "-" {
            return Err(format!("invalid number at byte {start}"));
        }
        if !is_float {
            if let Ok(integer) = text.parse::<i64>() {
                return Ok(Json::Int(integer));
            }
        }
        text.parse::<f64>()
            .map(number_json)
            .map_err(|_| format!("invalid number {text:?}"))
    }
}

fn newline(out: &mut String, indent: Option<usize>, depth: usize) {
    let Some(width) = indent else {
        return;
    };
    out.push('\n');
    for _ in 0..width * depth {
        out.push(' ');
    }
}

fn write_string(out: &mut String, text: &str) {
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
            // Other C0 controls are escaped as `\u00XX` with lowercase hex, as V8 does.
            character if (character as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", character as u32));
            }
            character => out.push(character),
        }
    }
    out.push('"');
}

/// `JSON.stringify(value)`, or `JSON.stringify(value, null, indent)` with an indent of spaces.
///
/// A `serde_json` object iterates in sorted order here, so this produces JavaScript's spelling of a
/// value and its numbers but not the caller's original key order. Callers that need that order build
/// a [`Json`] directly.
pub fn stringify(value: &Value, indent: Option<usize>) -> String {
    let json = Json::from_value(value);
    match indent {
        Some(indent) => json.to_pretty(indent),
        None => json.to_string(),
    }
}

/// A JSON object built from a `serde_json` map, in the map's iteration order.
pub fn json_object(object: &Map<String, Value>) -> Json {
    Json::from_value(&Value::Object(object.clone()))
}

/// `String(value)` for a double: the shortest round-tripping digits, plain notation for magnitudes
/// in `[1e-6, 1e21)` and exponent notation outside it (no zero padding, `e+21` and `e-7`).
pub fn js_number_to_string(value: f64) -> String {
    if !value.is_finite() {
        return if value.is_nan() {
            "NaN".to_string()
        } else if value > 0.0 {
            "Infinity".to_string()
        } else {
            "-Infinity".to_string()
        };
    }
    if value == 0.0 {
        return "0".to_string();
    }
    let magnitude = value.abs();
    if (1e-6..1e21).contains(&magnitude) {
        return format!("{value}");
    }
    let exponential = format!("{value:e}");
    let (mantissa, exponent) = exponential
        .split_once('e')
        .expect("exponential format always contains an exponent");
    let exponent: i32 = exponent.parse().expect("integer exponent");
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{}", exponent.abs())
}

/// A double as a [`Json`] the way `JSON.stringify` writes it: `2.0` becomes `2`.
pub fn number_json(value: f64) -> Json {
    if !value.is_finite() {
        return Json::Null;
    }
    if value.fract() == 0.0 && value.abs() < 9e15 {
        return Json::Int(value as i64);
    }
    Json::Float(value)
}

/// A double as a `serde_json` value, with the same rule. `Value::from(2.0f64)` keeps `2.0`, which
/// would compare unequal to the original's recorded `2`.
pub fn number_value(value: f64) -> Value {
    match number_json(value) {
        Json::Int(integer) => Value::from(integer),
        Json::Float(float) => Value::from(float),
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_fields_keep_the_order_they_were_declared_in() {
        let value = Json::object([
            ("jsonrpc", Json::string("2.0")),
            ("id", Json::Int(1)),
            ("method", Json::string("initialize")),
            ("params", Json::Object(Vec::new())),
        ]);
        assert_eq!(
            value.to_string(),
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#
        );
    }

    #[test]
    fn indented_output_uses_the_requested_width() {
        assert_eq!(
            Json::object([("n", Json::Int(1))]).to_pretty(2),
            "{\n  \"n\": 1\n}"
        );
        assert_eq!(
            Json::Array(vec![Json::object([("id", Json::Int(1))])]).to_pretty(2),
            "[\n  {\n    \"id\": 1\n  }\n]"
        );
    }

    #[test]
    fn whole_floats_lose_their_trailing_zero() {
        assert_eq!(Json::Float(1.0).to_string(), "1");
        assert_eq!(number_json(1.0), Json::Int(1));
        assert_eq!(number_json(1.5), Json::Float(1.5));
        assert_eq!(number_json(1e21).to_string(), "1e+21");
        assert_eq!(number_json(1e-7).to_string(), "1e-7");
        assert_eq!(number_json(1e-6).to_string(), "0.000001");
    }

    #[test]
    fn empty_containers_stay_on_one_line() {
        let value = Json::object([
            ("a", Json::Object(Vec::new())),
            ("b", Json::Array(Vec::new())),
        ]);
        assert_eq!(value.to_pretty(2), "{\n  \"a\": {},\n  \"b\": []\n}");
    }

    #[test]
    fn strings_escape_like_javascript() {
        assert_eq!(
            Json::string("a\"b\\c\nd\u{1}e").to_string(),
            r#""a\"b\\c\nd\u0001e""#
        );
    }

    #[test]
    fn parsing_text_keeps_field_order_and_number_spelling() {
        let json = Json::parse(r#"{"z":1,"a":{"y":1.0,"x":[1,2.5,null,true,"s"]}}"#).expect("json");
        assert_eq!(
            json.to_string(),
            r#"{"z":1,"a":{"y":1,"x":[1,2.5,null,true,"s"]}}"#
        );
        // A re-serialized value is byte-identical to the text it was parsed from.
        let text = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"x","arguments":{}}}"#;
        assert_eq!(Json::parse(text).expect("json").to_string(), text);
    }

    #[test]
    fn parsing_reports_what_it_could_not_read() {
        assert!(Json::parse("{").is_err());
        assert!(Json::parse(r#"{"a":1"#).is_err());
        assert!(Json::parse("{}x").is_err());
        assert!(Json::parse("").is_err());
        // Escapes and their decoded characters.
        assert_eq!(
            Json::parse(r#""a\"b\\c\n\u0041""#).expect("json"),
            Json::String("a\"b\\c\nA".to_string())
        );
    }

    #[test]
    fn a_parsed_value_keeps_its_fields_and_numbers() {
        let value: Value = serde_json::from_str(r#"{"b":1,"a":[1,2.5,null,true]}"#).expect("json");
        let json = Json::from_value(&value);
        assert_eq!(json.to_string(), r#"{"a":[1,2.5,null,true],"b":1}"#);
    }
}
