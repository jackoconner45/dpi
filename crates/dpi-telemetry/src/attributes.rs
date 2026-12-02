// The attribute bag: the six value kinds an adapter accepts and the ordered map they live in.

use std::fmt;

use crate::js;

/// One attribute value: a scalar or a flat array of scalars.
///
/// The six variants are the original's `AttributeValue` union. There is no `null` and no nested
/// array, deliberately: an adapter that has to translate these into OpenTelemetry or Sentry types
/// gets a closed set.
#[derive(Clone, Debug, PartialEq)]
pub enum AttributeValue {
    /// A string.
    String(String),
    /// A double. Adapters accept any number; nothing here validates it.
    Number(f64),
    /// A boolean.
    Bool(bool),
    /// An array of strings.
    Strings(Vec<String>),
    /// An array of doubles.
    Numbers(Vec<f64>),
    /// An array of booleans.
    Bools(Vec<bool>),
}

impl AttributeValue {
    /// The value as `JSON.stringify` writes it: a bare number for [`AttributeValue::Number`], a
    /// quoted string for [`AttributeValue::String`], and an array of those.
    ///
    /// `render_trace` prints attribute values through this, so it is display output rather than
    /// transport encoding.
    pub fn to_json(&self) -> String {
        match self {
            AttributeValue::String(text) => js::quote(text),
            AttributeValue::Number(number) => js::number_to_string(*number),
            AttributeValue::Bool(true) => "true".to_string(),
            AttributeValue::Bool(false) => "false".to_string(),
            AttributeValue::Strings(items) => {
                let quoted: Vec<String> = items.iter().map(|item| js::quote(item)).collect();
                format!("[{}]", quoted.join(","))
            }
            AttributeValue::Numbers(items) => {
                let printed: Vec<String> = items
                    .iter()
                    .map(|item| js::number_to_string(*item))
                    .collect();
                format!("[{}]", printed.join(","))
            }
            AttributeValue::Bools(items) => {
                let printed: Vec<&str> = items
                    .iter()
                    .map(|item| if *item { "true" } else { "false" })
                    .collect();
                format!("[{}]", printed.join(","))
            }
        }
    }

    /// Whether the value is one of the three scalar kinds, which is what a store query matches on.
    pub fn as_scalar(&self) -> Option<ScalarValue> {
        match self {
            AttributeValue::String(text) => Some(ScalarValue::String(text.clone())),
            AttributeValue::Number(number) => Some(ScalarValue::Number(*number)),
            AttributeValue::Bool(value) => Some(ScalarValue::Bool(*value)),
            AttributeValue::Strings(_) | AttributeValue::Numbers(_) | AttributeValue::Bools(_) => {
                None
            }
        }
    }
}

/// A scalar attribute value, the only kind `TraceQuery` and `MetricQuery` can filter on.
#[derive(Clone, Debug, PartialEq)]
pub enum ScalarValue {
    /// A string.
    String(String),
    /// A double.
    Number(f64),
    /// A boolean.
    Bool(bool),
}

impl ScalarValue {
    /// The value as a JSON text, for the store's cursor and for query diagnostics.
    pub fn to_json(&self) -> String {
        match self {
            ScalarValue::String(text) => js::quote(text),
            ScalarValue::Number(number) => js::number_to_string(*number),
            ScalarValue::Bool(true) => "true".to_string(),
            ScalarValue::Bool(false) => "false".to_string(),
        }
    }

    /// `===` between the value and an attribute: kinds must match, numbers compare by value, and
    /// `-0` equals `0` while `NaN` equals nothing.
    pub fn strict_equals(&self, value: &AttributeValue) -> bool {
        match (self, value) {
            (ScalarValue::String(left), AttributeValue::String(right)) => left == right,
            (ScalarValue::Number(left), AttributeValue::Number(right)) => left == right,
            (ScalarValue::Bool(left), AttributeValue::Bool(right)) => left == right,
            _ => false,
        }
    }
}

impl From<&str> for AttributeValue {
    fn from(text: &str) -> AttributeValue {
        AttributeValue::String(text.to_string())
    }
}

impl From<String> for AttributeValue {
    fn from(text: String) -> AttributeValue {
        AttributeValue::String(text)
    }
}

impl From<f64> for AttributeValue {
    fn from(value: f64) -> AttributeValue {
        AttributeValue::Number(value)
    }
}

impl From<bool> for AttributeValue {
    fn from(value: bool) -> AttributeValue {
        AttributeValue::Bool(value)
    }
}

impl From<Vec<String>> for AttributeValue {
    fn from(items: Vec<String>) -> AttributeValue {
        AttributeValue::Strings(items)
    }
}

impl From<Vec<f64>> for AttributeValue {
    fn from(items: Vec<f64>) -> AttributeValue {
        AttributeValue::Numbers(items)
    }
}

impl From<Vec<bool>> for AttributeValue {
    fn from(items: Vec<bool>) -> AttributeValue {
        AttributeValue::Bools(items)
    }
}

impl From<ScalarValue> for AttributeValue {
    fn from(value: ScalarValue) -> AttributeValue {
        match value {
            ScalarValue::String(text) => AttributeValue::String(text),
            ScalarValue::Number(number) => AttributeValue::Number(number),
            ScalarValue::Bool(flag) => AttributeValue::Bool(flag),
        }
    }
}

impl fmt::Display for AttributeValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_json())
    }
}

/// A bag of attributes, in JavaScript property order.
///
/// The original's `SpanAttributes` is an ordinary object, and the port has to match three of that
/// type's behaviours rather than a map's: `setAttributes` merges, with a later value replacing an
/// earlier one for the same key and leaving the key's *position* alone; array-index keys (`"0"`,
/// `"12"`) sort ahead of the rest, in ascending numeric order, because that is the order
/// `Object.entries` yields; and everything else keeps insertion order. A `BTreeMap` would sort
/// every name and a `HashMap` would not iterate at all in a stable order, so the bag is an ordered
/// vector with the JavaScript ordering applied where it is observed.
#[derive(Clone, Debug, Default)]
pub struct SpanAttributes {
    entries: Vec<(String, AttributeValue)>,
}

impl SpanAttributes {
    /// An empty bag.
    pub fn new() -> SpanAttributes {
        SpanAttributes {
            entries: Vec::new(),
        }
    }

    /// A bag from entries; a later duplicate key replaces the earlier value in place.
    pub fn from_entries<I, K, V>(entries: I) -> SpanAttributes
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<AttributeValue>,
    {
        let mut bag = SpanAttributes::new();
        for (name, value) in entries {
            bag.insert(name, value);
        }
        bag
    }

    /// Sets a value, replacing an existing key's value without moving the key.
    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<AttributeValue>) {
        let name = name.into();
        let value = value.into();
        if let Some(existing) = self.entries.iter_mut().find(|(key, _)| *key == name) {
            existing.1 = value;
        } else {
            self.entries.push((name, value));
        }
    }

    /// Sets a value only if the key is absent.
    pub fn insert_absent(&mut self, name: impl Into<String>, value: impl Into<AttributeValue>) {
        let name = name.into();
        if !self.entries.iter().any(|(key, _)| *key == name) {
            self.entries.push((name, value.into()));
        }
    }

    /// The value for a name.
    pub fn get(&self, name: &str) -> Option<&AttributeValue> {
        self.entries
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }

    /// Whether the bag has no attributes.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many attributes the bag holds.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// The entries in JavaScript property order: array indices ascending, then insertion order.
    pub fn ordered(&self) -> Vec<(&str, &AttributeValue)> {
        let mut ordered: Vec<(&str, &AttributeValue)> = self
            .entries
            .iter()
            .map(|(name, value)| (name.as_str(), value))
            .collect();
        // `sort_by` is stable and `false < true`, so a key that is an index sorts first while both
        // groups keep their relative order; only the index group's numeric order comes from here.
        ordered.sort_by_key(|(name, _)| match js::array_index(name) {
            Some(index) => (0, index),
            None => (1, 0),
        });
        ordered
    }

    /// A copy whose array values are cloned, as an adapter stores attributes.
    pub fn detached(&self) -> SpanAttributes {
        self.clone()
    }

    /// Merges `other` into this bag, as repeated `setAttributes` calls do.
    pub fn merge(&mut self, other: &SpanAttributes) {
        for (name, value) in &other.entries {
            self.insert(name.clone(), value.clone());
        }
    }
}

impl PartialEq for SpanAttributes {
    /// Bags are equal when they hold the same names with strictly equal values, regardless of
    /// order. `NaN` never equals itself, as `Object.is`-free strict equality does not.
    fn eq(&self, other: &SpanAttributes) -> bool {
        if self.entries.len() != other.entries.len() {
            return false;
        }
        self.entries.iter().all(|(name, value)| {
            other
                .get(name)
                .is_some_and(|candidate| attribute_equals(value, candidate))
        })
    }
}

fn attribute_equals(left: &AttributeValue, right: &AttributeValue) -> bool {
    match (left, right) {
        (AttributeValue::Strings(left), AttributeValue::Strings(right)) => left == right,
        (AttributeValue::Numbers(left), AttributeValue::Numbers(right)) => left == right,
        (AttributeValue::Bools(left), AttributeValue::Bools(right)) => left == right,
        (AttributeValue::String(left), AttributeValue::String(right)) => left == right,
        (AttributeValue::Number(left), AttributeValue::Number(right)) => left == right,
        (AttributeValue::Bool(left), AttributeValue::Bool(right)) => left == right,
        _ => false,
    }
}

impl FromIterator<(String, AttributeValue)> for SpanAttributes {
    fn from_iter<I: IntoIterator<Item = (String, AttributeValue)>>(iter: I) -> SpanAttributes {
        SpanAttributes::from_entries(iter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_replace_without_moving_keys() {
        let mut bag = SpanAttributes::from_entries([("a", "first"), ("b", "second")]);
        bag.insert("a", "third");
        let names: Vec<&str> = bag.ordered().into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(
            bag.get("a"),
            Some(&AttributeValue::String("third".to_string()))
        );
    }

    #[test]
    fn index_keys_come_first_in_numeric_order() {
        let bag = SpanAttributes::from_entries([("b", 1.0), ("10", 2.0), ("2", 3.0), ("a", 4.0)]);
        let names: Vec<&str> = bag.ordered().into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["2", "10", "b", "a"]);
    }

    #[test]
    fn values_print_as_json() {
        assert_eq!(AttributeValue::from("a b").to_json(), "\"a b\"");
        assert_eq!(AttributeValue::from(2.0).to_json(), "2");
        assert_eq!(
            AttributeValue::from(vec!["a".to_string(), "b".to_string()]).to_json(),
            "[\"a\",\"b\"]"
        );
        assert_eq!(AttributeValue::from(vec![1.0, 2.5]).to_json(), "[1,2.5]");
        assert_eq!(
            AttributeValue::from(vec![true, false]).to_json(),
            "[true,false]"
        );
    }
}
