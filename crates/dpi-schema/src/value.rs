// The values a schema validates: JSON plus the three kinds that never pass through JSON.

use std::rc::Rc;

use crate::bigint::BigInt;

/// A value a schema is checked against.
///
/// JSON's six kinds plus the three the original supports as an extension for values that never reach
/// the wire: `bytes` (a `Uint8Array`), `bigint` (TypeBox's `Type.BigInt`) and `undefined` (TypeBox's
/// `Type.Undefined`). `undefined` and `bigint` are also how a *schema* can say things plain JSON
/// cannot, which is why they exist here rather than only in a test helper.
///
/// Arrays and objects are `Rc`-shared so a clone is free and coercion can hand back the very value
/// it was given when nothing changed, which is the original's `coerce(value) === value` guarantee.
#[derive(Clone, Debug)]
pub enum Value {
    /// JSON `null`.
    Null,
    /// JavaScript `undefined`; a property holding it counts as absent.
    Undefined,
    /// JSON `true`/`false`.
    Bool(bool),
    /// A finite or non-finite double. Only a value built in code is ever NaN or infinite: JSON has no
    /// such number, though `JSON.parse("1e999")` yields `Infinity`, and this parser does the same.
    Number(f64),
    /// An arbitrary-precision integer, TypeBox's `Type.BigInt`.
    BigInt(Rc<BigInt>),
    /// A string. Code points, not UTF-16 units: Rust strings cannot hold an unpaired surrogate, and
    /// the suite's unpaired-surrogate cases only appear inside ECMAScript regex sources.
    String(Rc<str>),
    /// A byte string, `{ type: "bytes" }`.
    Bytes(Rc<Vec<u8>>),
    /// A JSON array, in order.
    Array(Rc<Vec<Value>>),
    /// A JSON object, in JavaScript property order (see [`Object`]).
    Object(Rc<Object>),
}

impl Value {
    /// A string value.
    pub fn string(text: impl Into<Rc<str>>) -> Value {
        Value::String(text.into())
    }

    /// A number value.
    pub fn number(value: f64) -> Value {
        Value::Number(value)
    }

    /// An array value.
    pub fn array(items: impl IntoIterator<Item = Value>) -> Value {
        Value::Array(Rc::new(items.into_iter().collect()))
    }

    /// An object value from entries, in the order given except where JavaScript would reorder them.
    pub fn object<I, K>(entries: I) -> Value
    where
        I: IntoIterator<Item = (K, Value)>,
        K: Into<Rc<str>>,
    {
        let mut object = Object::default();
        for (key, value) in entries {
            object.insert(key.into(), value);
        }
        Value::Object(Rc::new(object))
    }

    /// The value's JSON type name, as the original's error messages spell it.
    ///
    /// `integer` is a *number* here: the original reports the narrower name when the value happens to
    /// be integral, which is what a user reading `expected integer, got string` expects to see.
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Undefined => "undefined",
            Value::Bool(_) => "boolean",
            Value::Number(n) if n.is_nan() => "NaN",
            Value::Number(n) if n.is_infinite() => {
                if *n > 0.0 {
                    "Infinity"
                } else {
                    "-Infinity"
                }
            }
            Value::Number(n) if is_integer(*n) => "integer",
            Value::Number(_) => "number",
            Value::BigInt(_) => "bigint",
            Value::String(_) => "string",
            Value::Bytes(_) => "bytes",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        }
    }

    /// The type-mask bits of the value, as `checks.ts`'s `typeBits` assigns them.
    ///
    /// An integer carries both the `number` and `integer` bits, and a non-finite number carries
    /// neither, so a `type: ["number", "integer"]` check is one bit test.
    pub fn type_bits(&self) -> u16 {
        match self {
            Value::String(_) => TYPE_STRING,
            Value::Number(n) => {
                if is_integer(*n) {
                    TYPE_NUMBER | TYPE_INTEGER
                } else if n.is_finite() {
                    TYPE_NUMBER
                } else {
                    0
                }
            }
            Value::Bool(_) => TYPE_BOOLEAN,
            Value::Null => TYPE_NULL,
            Value::Array(_) => TYPE_ARRAY,
            Value::Object(_) => TYPE_OBJECT,
            Value::Bytes(_) => TYPE_BYTES,
            Value::BigInt(_) => TYPE_BIGINT,
            Value::Undefined => TYPE_UNDEFINED,
        }
    }

    /// The single type name of a value carrying exactly one type bit, for `type: "..."` checks.
    pub fn is_type(&self, name: &str) -> bool {
        match name {
            "string" => matches!(self, Value::String(_)),
            // `Number.isFinite`: JSON has no NaN or Infinity, but a value built in code can be one.
            "number" => matches!(self, Value::Number(n) if n.is_finite()),
            "integer" => matches!(self, Value::Number(n) if is_integer(*n)),
            "boolean" => matches!(self, Value::Bool(_)),
            "null" => matches!(self, Value::Null),
            "array" => matches!(self, Value::Array(_)),
            "object" => self.is_object(),
            "bytes" => matches!(self, Value::Bytes(_)),
            "bigint" => matches!(self, Value::BigInt(_)),
            "undefined" => matches!(self, Value::Undefined),
            // An unknown type name, including one that names an `Object.prototype` member, matches
            // nothing: `TYPE_CHECKS.get(name) ?? NEVER`.
            _ => false,
        }
    }

    /// Whether the value is a JSON object (not null, an array or bytes).
    pub fn is_object(&self) -> bool {
        matches!(self, Value::Object(_))
    }

    /// The text of a string value, which is what a keyword holding a URI or a name carries.
    pub fn as_str_value(&self) -> Option<&str> {
        match self {
            Value::String(text) => Some(text),
            _ => None,
        }
    }

    /// The items of an array, which is what a suite test reads its data through.
    pub fn as_array(&self) -> Option<&Vec<Value>> {
        match self {
            Value::Array(items) => Some(items),
            _ => None,
        }
    }

    /// The text of a string, with the shorter name a test reads it through.
    pub fn as_str(&self) -> Option<&str> {
        self.as_str_value()
    }

    /// The entries of an object, or an empty slice for anything else.
    pub fn properties(&self) -> &[(Rc<str>, Value)] {
        match self {
            Value::Object(object) => object.entries.as_slice(),
            _ => &[],
        }
    }

    /// A property by name, as `o[key]` reads it: `None` when the object does not have it.
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Object(object) => object.get(key),
            _ => None,
        }
    }

    /// The items of an array, or an empty slice for anything else.
    pub fn items(&self) -> &[Value] {
        match self {
            Value::Array(items) => items.as_slice(),
            _ => &[],
        }
    }

    /// The bytes of a byte string, or an empty slice for anything else.
    pub fn bytes(&self) -> &[u8] {
        match self {
            Value::Bytes(bytes) => bytes.as_slice(),
            _ => &[],
        }
    }
}

/// The `type` bits of [`Value::type_bits`], named after the original's `TYPE_BITS`.
pub const TYPE_STRING: u16 = 1;
/// See [`TYPE_STRING`].
pub const TYPE_NUMBER: u16 = 2;
/// See [`TYPE_STRING`].
pub const TYPE_INTEGER: u16 = 4;
/// See [`TYPE_STRING`].
pub const TYPE_BOOLEAN: u16 = 8;
/// See [`TYPE_STRING`].
pub const TYPE_NULL: u16 = 16;
/// See [`TYPE_STRING`].
pub const TYPE_ARRAY: u16 = 32;
/// See [`TYPE_STRING`].
pub const TYPE_OBJECT: u16 = 64;
/// See [`TYPE_STRING`].
pub const TYPE_BYTES: u16 = 128;
/// See [`TYPE_STRING`].
pub const TYPE_BIGINT: u16 = 256;
/// See [`TYPE_STRING`].
pub const TYPE_UNDEFINED: u16 = 512;

/// The bits of a `type` name; an unknown name adds none.
pub fn type_bit(name: &str) -> u16 {
    match name {
        "string" => TYPE_STRING,
        "number" => TYPE_NUMBER,
        "integer" => TYPE_INTEGER,
        "boolean" => TYPE_BOOLEAN,
        "null" => TYPE_NULL,
        "array" => TYPE_ARRAY,
        "object" => TYPE_OBJECT,
        "bytes" => TYPE_BYTES,
        "bigint" => TYPE_BIGINT,
        "undefined" => TYPE_UNDEFINED,
        _ => 0,
    }
}

/// `Number.isInteger`: finite and integral. JavaScript's `-0` is an integer, and so is `2.0`.
pub fn is_integer(value: f64) -> bool {
    value.is_finite() && value.fract() == 0.0
}

/// A JSON object: entries in JavaScript property order.
///
/// JavaScript orders a plain object's own keys with canonical array indexes first, ascending, then
/// every other key in insertion order. A schema's `properties`, and a value's keys as `errors()`
/// walks them, are read in that order, so an object here keeps it: [`Object::insert`] places an
/// index-like key among the leading indexes and appends anything else.
#[derive(Clone, Debug, Default)]
pub struct Object {
    entries: Vec<(Rc<str>, Value)>,
}

impl Object {
    /// Sets `key`, keeping an existing key's position, as JavaScript assignment does.
    pub fn insert(&mut self, key: Rc<str>, value: Value) {
        if let Some(index) = self.position(&key) {
            self.entries[index].1 = value;
            return;
        }
        let at = self.index_position(&key);
        self.entries.insert(at, (key, value));
    }

    /// Removes `key`, returning its value.
    pub fn remove(&mut self, key: &str) -> Option<Value> {
        let index = self.position(key)?;
        Some(self.entries.remove(index).1)
    }

    /// A value by key.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.position(key).map(|index| &self.entries[index].1)
    }

    /// Whether the object has `key` as an own property (`Object.hasOwn`).
    pub fn has(&self, key: &str) -> bool {
        self.position(key).is_some()
    }

    /// The number of own properties.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the object has no own property.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The entries in JavaScript property order.
    pub fn iter(&self) -> std::slice::Iter<'_, (Rc<str>, Value)> {
        self.entries.iter()
    }

    fn position(&self, key: &str) -> Option<usize> {
        self.entries.iter().position(|(name, _)| &**name == key)
    }

    /// The entries as a slice.
    pub fn as_slice(&self) -> &[(Rc<str>, Value)] {
        &self.entries
    }

    // Where a new key goes: a canonical index belongs in the leading, ascending run of indexes.
    fn index_position(&self, key: &str) -> usize {
        let Some(index) = array_index(key) else {
            return self.entries.len();
        };
        let mut at = 0;
        while at < self.entries.len() {
            match array_index(&self.entries[at].0) {
                Some(other) if other < index => at += 1,
                _ => break,
            }
        }
        at
    }
}

/// The value of `key` as a canonical array index (`ToString(ToUint32(key)) === key`, below 2^32 - 1).
pub fn array_index(key: &str) -> Option<u32> {
    if key == "0" {
        return Some(0);
    }
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes[0] == b'0' || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    match key.parse::<u32>() {
        // 2^32 - 1 is not an index; JavaScript stops treating keys as indexes there.
        Ok(index) if index < u32::MAX => Some(index),
        _ => None,
    }
}

impl PartialEq for Value {
    // Structural equality, which is what a test asserting an expected value wants; `const` and `enum`
    // use [`deep_equal`] directly so the intent is visible where it matters.
    fn eq(&self, other: &Value) -> bool {
        deep_equal(self, other)
    }
}

impl PartialEq for Object {
    fn eq(&self, other: &Object) -> bool {
        self.len() == other.len()
            && self
                .iter()
                .all(|(key, value)| other.get(key).is_some_and(|other| value == other))
    }
}

impl PartialEq<str> for Value {
    fn eq(&self, other: &str) -> bool {
        matches!(self, Value::String(text) if &**text == other)
    }
}

impl PartialEq<&str> for Value {
    fn eq(&self, other: &&str) -> bool {
        self == *other
    }
}

/// JSON equality, as `const`, `enum` and `uniqueItems` compare (the original's `deepEqual`).
///
/// Numbers compare like `===`: `-0` equals `0` and `NaN` equals nothing. Key order does not matter.
pub fn deep_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) | (Value::Undefined, Value::Undefined) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => x == y,
        (Value::BigInt(x), Value::BigInt(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Bytes(x), Value::Bytes(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(i, j)| deep_equal(i, j))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(key, value)| y.get(key).is_some_and(|other| deep_equal(value, other)))
        }
        _ => false,
    }
}

/// `Object.is`: equality that tells `-0` from `0` and `NaN` from `NaN`.
///
/// Coercion's re-entry guard compares a (schema, value) pair with `Object.is`, where `-0` and `0`
/// are different values being converted.
pub fn object_is(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if x.is_nan() && y.is_nan() {
                true
            } else if *x == 0.0 && *y == 0.0 {
                x.is_sign_negative() == y.is_sign_negative()
            } else {
                x == y
            }
        }
        _ => deep_equal(a, b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_keep_javascript_property_order() {
        let mut object = Object::default();
        object.insert("b".into(), Value::Null);
        object.insert("2".into(), Value::Null);
        object.insert("a".into(), Value::Null);
        object.insert("0".into(), Value::Null);
        object.insert("b".into(), Value::Bool(true));
        let keys: Vec<&str> = object.iter().map(|(key, _)| &**key).collect();
        assert_eq!(keys, ["0", "2", "b", "a"]);
        assert_eq!(object.get("b"), Some(&Value::Bool(true)));
    }

    #[test]
    fn array_indexes_follow_javascript() {
        assert_eq!(array_index("0"), Some(0));
        assert_eq!(array_index("10"), Some(10));
        assert_eq!(array_index("01"), None);
        assert_eq!(array_index("-1"), None);
        assert_eq!(array_index("4294967295"), None);
        assert_eq!(array_index("4294967294"), Some(4_294_967_294));
    }
}
