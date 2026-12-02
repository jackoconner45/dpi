// Round-trip carrier for fields the Rust types do not name.
//
// The TypeScript interfaces are open in practice: a provider adapter attaches `reasoning_details`,
// a session file written by a newer dpi carries a field this crate has not heard of, and
// `structuredContent`-style extension points are explicitly arbitrary. A port that drops unknown
// members silently loses data on replay, and `toToolDeclaration`'s JSON round-trip in
// `utils/transcript.ts` exists precisely because that data is expected to survive one.
//
// Every struct ends with `#[serde(flatten)] extra: Extra`. A named member takes its own field;
// everything else lands here and is written back in place. The alternative - rejecting unknown
// fields, or dropping them - would break recorded transcripts, which is the one thing this crate's
// oracle is about.
//
// The values are [`JsonValue`]s rather than raw text: `serde`'s `flatten` deserialises through an
// internal buffer that cannot hand out borrowed raw JSON, and `JsonValue` already reproduces
// `JSON.stringify`'s number text and key order, so nothing is lost by owning them.

use std::fmt;

use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::json::{JsonObject, JsonValue, javascript_key_order};

/// Unknown fields of one object, retained verbatim.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Extra {
    entries: Vec<(String, JsonValue)>,
}

impl Extra {
    /// An object with no unknown fields.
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

    /// The number of unknown fields.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether there are no unknown fields.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The unknown fields as a regular JSON object.
    #[must_use]
    pub fn to_json_object(&self) -> JsonObject {
        self.entries
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    }
}

impl Serialize for Extra {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let keys: Vec<&str> = self.entries.iter().map(|(name, _)| name.as_str()).collect();
        let order = javascript_key_order(&keys);
        let mut map = serializer.serialize_map(Some(self.entries.len()))?;
        for index in order {
            let (key, value) = &self.entries[index];
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Extra {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ExtraVisitor;

        impl<'de> Visitor<'de> for ExtraVisitor {
            type Value = Extra;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Extra, A::Error> {
                let mut entries = Extra::new();
                while let Some((key, value)) = map.next_entry::<String, JsonValue>()? {
                    entries.insert(key, value);
                }
                Ok(entries)
            }
        }

        deserializer.deserialize_map(ExtraVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_fields_survive_a_round_trip_verbatim() {
        let text = r#"{"alpha":[1,2.5],"beta":{"deep":null},"gamma":"x"}"#;
        let extra: Extra = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&extra).unwrap(), text);
        assert_eq!(extra.len(), 3);
        assert!(extra.contains_key("beta"));
    }

    #[test]
    fn number_text_is_normalised_the_way_javascript_normalises_it() {
        // `JSON.stringify` re-formats numbers it is given, so `3.0` becomes `3` and `1e-6` becomes
        // `0.000001`; the value is what survives, and that is what this preserves.
        let extra: Extra = serde_json::from_str(r#"{"n":1e-6,"m":3.0}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&extra).unwrap(),
            r#"{"n":0.000001,"m":3}"#
        );
    }

    #[test]
    fn integer_like_keys_serialise_first() {
        let extra: Extra = serde_json::from_str(r#"{"b":1,"2":2}"#).unwrap();
        assert_eq!(serde_json::to_string(&extra).unwrap(), r#"{"2":2,"b":1}"#);
    }

    #[test]
    fn empty_extra_serialises_as_an_empty_object() {
        assert_eq!(serde_json::to_string(&Extra::new()).unwrap(), "{}");
    }
}
