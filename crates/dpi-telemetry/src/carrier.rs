// The propagation carrier: an opaque, JSON-safe string map owned by one adapter.

use crate::js;

/// Opaque, JSON-serializable adapter-owned propagation data.
///
/// The original's `TelemetryCarrier` is `Record<string, string>`. Only three things matter about it:
/// it survives a JSON round trip, its keys are the adapter's business (this crate's in-memory
/// adapter uses `dpi-memory-scope`, `dpi-memory-span` and `dpi-memory-trace`), and its order is
/// insertion order, because a carrier is printed by tests and echoed by `inject`. An ordered vector
/// keeps all three without pulling in a JSON crate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TelemetryCarrier {
    entries: Vec<(String, String)>,
}

impl TelemetryCarrier {
    /// An empty carrier.
    pub fn new() -> TelemetryCarrier {
        TelemetryCarrier {
            entries: Vec::new(),
        }
    }

    /// A carrier from entries, in the order given; a later duplicate key replaces the earlier value.
    pub fn from_entries<I, K, V>(entries: I) -> TelemetryCarrier
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut carrier = TelemetryCarrier::new();
        for (key, value) in entries {
            carrier.insert(key, value);
        }
        carrier
    }

    /// Sets a key, keeping the position of one that already exists.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let key = key.into();
        let value = value.into();
        if let Some(existing) = self.entries.iter_mut().find(|(name, _)| *name == key) {
            existing.1 = value;
        } else {
            self.entries.push((key, value));
        }
    }

    /// The value for a key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    /// Whether the carrier holds no keys.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many keys the carrier holds.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// The entries in insertion order.
    pub fn entries(&self) -> &[(String, String)] {
        &self.entries
    }

    /// `JSON.stringify(carrier)`.
    pub fn to_json(&self) -> String {
        let mut out = String::from("{");
        for (index, (key, value)) in self.entries.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push_str(&js::quote(key));
            out.push(':');
            out.push_str(&js::quote(value));
        }
        out.push('}');
        out
    }
}

impl FromIterator<(String, String)> for TelemetryCarrier {
    fn from_iter<I: IntoIterator<Item = (String, String)>>(iter: I) -> TelemetryCarrier {
        TelemetryCarrier::from_entries(iter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prints_as_a_json_object() {
        let carrier =
            TelemetryCarrier::from_entries([("dpi-memory-scope", "s"), ("dpi-memory-span", "1")]);
        assert_eq!(
            carrier.to_json(),
            "{\"dpi-memory-scope\":\"s\",\"dpi-memory-span\":\"1\"}"
        );
        assert_eq!(TelemetryCarrier::new().to_json(), "{}");
    }

    #[test]
    fn later_keys_keep_their_position() {
        let mut carrier = TelemetryCarrier::from_entries([("a", "1"), ("b", "2")]);
        carrier.insert("a", "3");
        assert_eq!(carrier.entries()[0], ("a".to_string(), "3".to_string()));
        assert_eq!(carrier.get("b"), Some("2"));
    }
}
