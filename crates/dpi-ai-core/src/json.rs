// JSON values with JavaScript's object semantics.
//
// `types.ts` uses `JsonValue`/`JsonObject` for everything a provider hands to us untyped: tool-call
// arguments, tool-result `details`, provider `metadata`, sampling parameters, classifier state.
// Those values are stored in session files and replayed, and a session record written by dpi must
// read back byte for byte, so a generic map with sorted keys is not good enough:
//
//   * Key order. `JSON.stringify` emits integer-like keys first, in ascending numeric order, then
//     the remaining keys in insertion order. `sections` in `SystemMessage` is exactly this case,
//     which is why its doc comment warns about integer-like names.
//   * Number text. `JSON.stringify(1e-6)` is `"0.000001"`, and `JSON.stringify(3.0)` is `"3"`;
//     `serde_json`'s own `Value` writes `1e-6` and `3.0`. `JsNumber` carries the difference.
//   * Duplicate keys. JavaScript keeps the last value at the first key's position; a plain
//     `HashMap` keeps one arbitrary entry.
//
// Hence this module's own value type instead of `serde_json::Value`. `serde_json` is still the
// serializer/parser; it is the wire format.

use std::fmt;

use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::js_number::JsNumber;

/// Any JSON value, preserving key order and number text.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum JsonValue {
    /// `null`.
    #[default]
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A number, formatted the way `JSON.stringify` would have written it.
    Number(JsNumber),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<JsonValue>),
    /// An object.
    Object(JsonObject),
}

impl JsonValue {
    /// The object's entries, or `None` for any other kind.
    #[must_use]
    pub fn as_object(&self) -> Option<&JsonObject> {
        match self {
            Self::Object(object) => Some(object),
            _ => None,
        }
    }

    /// The array, or `None` for any other kind.
    #[must_use]
    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    /// The string, or `None` for any other kind.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    /// The number, or `None` for any other kind.
    #[must_use]
    pub fn as_number(&self) -> Option<JsNumber> {
        match self {
            Self::Number(number) => Some(*number),
            _ => None,
        }
    }

    /// The boolean, or `None` for any other kind.
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    /// Whether this is `null`.
    #[must_use]
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Whether two values have the same members in JavaScript property order.
    ///
    /// This is equality of the *text* `JSON.stringify` would write, which is not the same as
    /// [`PartialEq`]: that compares insertion order, while `JSON.stringify` moves integer-like keys
    /// to the front first. So `{"2":1,"b":2}` and `{"b":2,"2":1}` are equal by this test and unequal
    /// by `==`, and both answers are the right ones for their purpose. `declarationsEqual` in
    /// `utils/transcript.ts` compares serialised declarations, so it needs this one.
    #[must_use]
    pub fn equals_in_property_order(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Array(left), Self::Array(right)) => {
                left.len() == right.len()
                    && left
                        .iter()
                        .zip(right)
                        .all(|(left, right)| left.equals_in_property_order(right))
            }
            (Self::Object(left), Self::Object(right)) => {
                left.len() == right.len()
                    && left
                        .iter_in_property_order()
                        .zip(right.iter_in_property_order())
                        .all(|((left_key, left), (right_key, right))| {
                            left_key == right_key && left.equals_in_property_order(right)
                        })
            }
            _ => self == other,
        }
    }

    /// The value at `key` when this is an object.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.as_object().and_then(|object| object.get(key))
    }

    /// Parses JSON text.
    ///
    /// Kept off the `Deserialize` impl so a caller at a trust boundary can report a parse error
    /// rather than a deserializer failure.
    pub fn parse(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }

    /// The JSON text of this value.
    pub fn to_json_text(&self) -> String {
        serde_json::to_string(self).expect("JSON values always serialise")
    }
}

impl From<&str> for JsonValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_string())
    }
}

impl From<String> for JsonValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<bool> for JsonValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<JsNumber> for JsonValue {
    fn from(value: JsNumber) -> Self {
        Self::Number(value)
    }
}

impl From<f64> for JsonValue {
    fn from(value: f64) -> Self {
        Self::Number(JsNumber::new(value))
    }
}

impl From<i64> for JsonValue {
    fn from(value: i64) -> Self {
        Self::Number(JsNumber::from(value))
    }
}

impl From<u64> for JsonValue {
    fn from(value: u64) -> Self {
        Self::Number(JsNumber::from(value))
    }
}

impl From<Vec<JsonValue>> for JsonValue {
    fn from(value: Vec<JsonValue>) -> Self {
        Self::Array(value)
    }
}

impl From<JsonObject> for JsonValue {
    fn from(value: JsonObject) -> Self {
        Self::Object(value)
    }
}

impl From<serde_json::Value> for JsonValue {
    /// Converts a `serde_json::Value`, for a caller that built one with `json!` or parsed it with
    /// `serde_json` directly. The conversion is lossy only in duplicate object keys, which
    /// `serde_json`'s `preserve_order` feature already collapsed.
    fn from(value: serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(flag) => Self::Bool(flag),
            serde_json::Value::Number(number) => Self::Number(JsNumber::new(
                number.as_f64().expect("JSON numbers are finite floats"),
            )),
            serde_json::Value::String(text) => Self::String(text),
            serde_json::Value::Array(items) => {
                Self::Array(items.into_iter().map(Self::from).collect())
            }
            serde_json::Value::Object(map) => Self::Object(
                map.into_iter()
                    .map(|(key, value)| (key, Self::from(value)))
                    .collect(),
            ),
        }
    }
}

impl From<JsonValue> for serde_json::Value {
    fn from(value: JsonValue) -> Self {
        match value {
            JsonValue::Null => Self::Null,
            JsonValue::Bool(flag) => Self::Bool(flag),
            JsonValue::Number(number) => Self::Number(
                serde_json::Number::from_f64(number.get()).unwrap_or(serde_json::Number::from(0)),
            ),
            JsonValue::String(text) => Self::String(text),
            JsonValue::Array(items) => Self::Array(items.into_iter().map(Self::from).collect()),
            JsonValue::Object(object) => Self::Object(
                object
                    .iter()
                    .map(|(key, value)| (key.to_string(), Self::from(value.clone())))
                    .collect(),
            ),
        }
    }
}

impl Serialize for JsonValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(value) => serializer.serialize_bool(*value),
            Self::Number(number) => number.serialize(serializer),
            Self::String(text) => serializer.serialize_str(text),
            Self::Array(items) => {
                let mut sequence = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    sequence.serialize_element(item)?;
                }
                sequence.end()
            }
            Self::Object(object) => object.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for JsonValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ValueVisitor;

        impl<'de> Visitor<'de> for ValueVisitor {
            type Value = JsonValue;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any JSON value")
            }

            fn visit_unit<E>(self) -> Result<JsonValue, E> {
                Ok(JsonValue::Null)
            }

            fn visit_none<E>(self) -> Result<JsonValue, E> {
                Ok(JsonValue::Null)
            }

            fn visit_bool<E>(self, value: bool) -> Result<JsonValue, E> {
                Ok(JsonValue::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<JsonValue, E> {
                Ok(JsonValue::Number(JsNumber::from(value)))
            }

            fn visit_u64<E>(self, value: u64) -> Result<JsonValue, E> {
                Ok(JsonValue::Number(JsNumber::from(value)))
            }

            fn visit_f64<E>(self, value: f64) -> Result<JsonValue, E> {
                Ok(JsonValue::Number(JsNumber::new(value)))
            }

            fn visit_str<E>(self, value: &str) -> Result<JsonValue, E> {
                Ok(JsonValue::String(value.to_string()))
            }

            fn visit_string<E>(self, value: String) -> Result<JsonValue, E> {
                Ok(JsonValue::String(value))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<JsonValue, A::Error> {
                let mut items = Vec::with_capacity(sequence.size_hint().unwrap_or(0));
                while let Some(item) = sequence.next_element()? {
                    items.push(item);
                }
                Ok(JsonValue::Array(items))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<JsonValue, A::Error> {
                Ok(JsonValue::Object(JsonObject::deserialize_map(map)?))
            }
        }

        deserializer.deserialize_any(ValueVisitor)
    }
}

/// A JSON object: insertion-ordered, serialised in JavaScript's property order.
///
/// `insert` replaces a present key's value without moving it, as JavaScript assignment does.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JsonObject {
    entries: Vec<(String, JsonValue)>,
}

impl JsonObject {
    /// An empty object.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Adds or replaces `key`.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<JsonValue>) {
        let key = key.into();
        let value = value.into();
        match self.entries.iter_mut().find(|(name, _)| *name == key) {
            Some((_, existing)) => *existing = value,
            None => self.entries.push((key, value)),
        }
    }

    /// The value at `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    /// The value at `key`, mutably.
    #[must_use]
    pub fn get_mut(&mut self, key: &str) -> Option<&mut JsonValue> {
        self.entries
            .iter_mut()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    /// Removes `key`, returning its value.
    pub fn remove(&mut self, key: &str) -> Option<JsonValue> {
        let index = self.entries.iter().position(|(name, _)| name == key)?;
        Some(self.entries.remove(index).1)
    }

    /// Whether `key` is present.
    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.entries.iter().any(|(name, _)| name == key)
    }

    /// The entries in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &JsonValue)> {
        self.entries
            .iter()
            .map(|(name, value)| (name.as_str(), value))
    }

    /// The keys in insertion order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(name, _)| name.as_str())
    }

    /// The entries in the order `JSON.stringify` writes them.
    ///
    /// [`Self::iter`] is insertion order, which is what a Rust consumer wants when it walks the
    /// members it holds. A writer reproducing JavaScript's output needs this order instead: integer-
    /// like keys first, ascending, then the rest in insertion order.
    pub fn iter_in_property_order(&self) -> impl Iterator<Item = (&str, &JsonValue)> {
        self.serialization_order().into_iter().map(move |index| {
            let (name, value) = &self.entries[index];
            (name.as_str(), value)
        })
    }

    /// The number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether there are no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn deserialize_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        let mut object = Self::new();
        while let Some((key, value)) = map.next_entry::<String, JsonValue>()? {
            object.insert(key, value);
        }
        Ok(object)
    }

    fn serialization_order(&self) -> Vec<usize> {
        javascript_key_order(&self.keys().collect::<Vec<_>>())
    }
}

impl<K: Into<String>, V: Into<JsonValue>> FromIterator<(K, V)> for JsonObject {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let mut object = Self::new();
        for (key, value) in iter {
            object.insert(key, value);
        }
        object
    }
}

impl Serialize for JsonObject {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.entries.len()))?;
        for key in self.serialization_order() {
            let value = &self.entries[key].1;
            map.serialize_entry(&self.entries[key].0, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for JsonObject {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor;

        impl<'de> Visitor<'de> for ObjectVisitor {
            type Value = JsonObject;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<JsonObject, A::Error> {
                JsonObject::deserialize_map(map)
            }
        }

        deserializer.deserialize_map(ObjectVisitor)
    }
}

/// `Option<JsonValue>` support where `null` is a value, not an absence.
///
/// `JsonValue` already has a `Null` variant, but `Option<JsonValue>`'s derived deserialiser maps a
/// present `null` to `None`, which would conflate "the field is absent" with "the field's value is
/// JSON null". `details` and `deferred.data` are typed `JsonValue`, so a producer that writes
/// `"details": null` means the latter and it has to survive. This module keeps the distinction:
/// absent stays `None`, present `null` becomes `Some(JsonValue::Null)`.
pub mod optional_json_value {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::JsonValue;

    pub fn serialize<S: Serializer>(
        value: &Option<JsonValue>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(inner) => inner.serialize(serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<JsonValue>, D::Error> {
        JsonValue::deserialize(deserializer).map(Some)
    }
}

/// A string-keyed map whose values all share one shape: `Record<string, V>` in `types.ts`.
///
/// Serialised in JavaScript's property order, like [`JsonObject`], because these records (`sections`,
/// `headers`, `requestMetadata`, `probabilities`) reach session files and provider request bodies.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OrderedMap<V> {
    entries: Vec<(String, V)>,
}

impl<V> OrderedMap<V> {
    /// An empty map.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Adds or replaces `key`.
    pub fn insert(&mut self, key: impl Into<String>, value: V) {
        let key = key.into();
        match self.entries.iter_mut().find(|(name, _)| *name == key) {
            Some((_, existing)) => *existing = value,
            None => self.entries.push((key, value)),
        }
    }

    /// The value at `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&V> {
        self.entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    /// Removes `key`, returning its value.
    pub fn remove(&mut self, key: &str) -> Option<V> {
        let index = self.entries.iter().position(|(name, _)| name == key)?;
        Some(self.entries.remove(index).1)
    }

    /// The keys in insertion order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(name, _)| name.as_str())
    }

    /// The entries in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &V)> {
        self.entries
            .iter()
            .map(|(name, value)| (name.as_str(), value))
    }

    /// The entries in the order `JSON.stringify` writes them.
    ///
    /// `Object.keys`/`Object.values` in the original see this order, not insertion order, when a
    /// record's keys are walked - `sections` rendering depends on it.
    pub fn iter_in_property_order(&self) -> impl Iterator<Item = (&str, &V)> {
        self.serialization_order().into_iter().map(move |index| {
            let (name, value) = &self.entries[index];
            (name.as_str(), value)
        })
    }

    /// The number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether there are no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn serialization_order(&self) -> Vec<usize> {
        javascript_key_order(
            &self
                .entries
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
        )
    }
}

impl<V: Serialize> Serialize for OrderedMap<V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.entries.len()))?;
        for index in self.serialization_order() {
            let (key, value) = &self.entries[index];
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de, V: Deserialize<'de>> Deserialize<'de> for OrderedMap<V> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVisitor<V>(std::marker::PhantomData<V>);

        impl<'de, V: Deserialize<'de>> Visitor<'de> for MapVisitor<V> {
            type Value = OrderedMap<V>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<OrderedMap<V>, A::Error> {
                let mut entries = OrderedMap::new();
                while let Some((key, value)) = map.next_entry::<String, V>()? {
                    entries.insert(key, value);
                }
                Ok(entries)
            }
        }

        deserializer.deserialize_map(MapVisitor(std::marker::PhantomData))
    }
}

impl<K: Into<String>, V> FromIterator<(K, V)> for OrderedMap<V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let mut entries = Self::new();
        for (key, value) in iter {
            entries.insert(key, value);
        }
        entries
    }
}

/// JavaScript property order: integer-like keys first in ascending numeric order, then the rest in
/// insertion order. `keys` is already deduplicated, so this only partitions and sorts.
///
/// `JSON.stringify` applies this order to every object. A `Record<string, T>` in `types.ts` is a
/// JS object, so it gets the same treatment; only arrays keep pure insertion order.
pub(crate) fn javascript_key_order(keys: &[&str]) -> Vec<usize> {
    let mut numeric: Vec<(u32, usize)> = Vec::new();
    let mut rest: Vec<usize> = Vec::new();
    for (index, key) in keys.iter().enumerate() {
        match array_index(key) {
            Some(value) => numeric.push((value, index)),
            None => rest.push(index),
        }
    }
    if numeric.is_empty() {
        return rest;
    }
    numeric.sort_unstable();
    let mut order: Vec<usize> = numeric.into_iter().map(|(_, index)| index).collect();
    order.extend(rest);
    order
}

/// The array-index value of `key`, if it is one: the canonical decimal text of an integer in
/// `0..=2^32 - 2`. `"01"`, `"-1"` and `"4294967295"` are not array indices, so JavaScript treats
/// them as ordinary string keys.
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty() || key.len() > 10 {
        return None;
    }
    if key.len() > 1 && key.starts_with('0') {
        return None;
    }
    if !key.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value: u32 = key.parse().ok()?;
    (value < u32::MAX).then_some(value)
}

// `JsonObject::serialization_order` is the same rule as `OrderedMap`'s; both delegate to
// `javascript_property_order`.

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(text: &str) -> String {
        let value: JsonValue = serde_json::from_str(text).expect("parse");
        serde_json::to_string(&value).expect("serialise")
    }

    #[test]
    fn number_text_survives_a_round_trip() {
        assert_eq!(
            round_trip("[3,1e-6,0.1,1e21,2.5e-8]"),
            "[3,0.000001,0.1,1e+21,2.5e-8]"
        );
    }

    #[test]
    fn integer_like_keys_move_to_the_front() {
        assert_eq!(
            round_trip(r#"{"b":1,"2":2,"a":3,"10":4}"#),
            r#"{"2":2,"10":4,"b":1,"a":3}"#
        );
        // Not canonical array indices, so they stay in insertion order.
        assert_eq!(
            round_trip(r#"{"01":1,"-1":2,"4294967295":3}"#),
            r#"{"01":1,"-1":2,"4294967295":3}"#
        );
    }

    #[test]
    fn duplicate_keys_keep_the_first_position() {
        assert_eq!(round_trip(r#"{"a":1,"b":2,"a":3}"#), r#"{"a":3,"b":2}"#);
    }

    #[test]
    fn nested_values_keep_their_shape() {
        let text = r#"{"a":[{"b":null},[],{}],"c":"x"}"#;
        assert_eq!(round_trip(text), text);
    }

    #[test]
    fn ordered_map_serialises_in_property_order() {
        let mut map: OrderedMap<JsNumber> = OrderedMap::new();
        map.insert("b", JsNumber::new(1.0));
        map.insert("1", JsNumber::new(2.0));
        map.insert("a", JsNumber::new(3.0));
        assert_eq!(
            serde_json::to_string(&map).unwrap(),
            r#"{"1":2,"b":1,"a":3}"#
        );
        assert_eq!(map.len(), 3);
        assert_eq!(map.get("a"), Some(&JsNumber::new(3.0)));
    }

    #[test]
    fn ordered_map_replaces_values_in_place() {
        let mut map: OrderedMap<String> = OrderedMap::new();
        map.insert("k", "first".to_string());
        map.insert("j", "other".to_string());
        map.insert("k", "second".to_string());
        assert_eq!(
            serde_json::to_string(&map).unwrap(),
            r#"{"k":"second","j":"other"}"#
        );
    }
}
