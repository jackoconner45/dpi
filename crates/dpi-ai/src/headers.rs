// Request and response headers with `Headers` semantics.
//
// `utils/headers.ts` has two shapes and both matter, because each produces a different wire record:
//
//   * **`Headers`**, used by the adapters that need `set`/`delete` after construction (Mistral's
//     affinity header, the header overrides). JavaScript's `Headers` lowercases every name, so a
//     recorded request shows `accept`, never `Accept`. `set` replaces a present name *in place*,
//     `delete` removes it, and adding a name again after a delete moves it to the end, so the record
//     is in insertion order.
//   * **`providerHeadersToRecord`**, which merges plain objects before they ever reach a `Headers`.
//     Later sources win per name, `null` removes a name, and the surviving name keeps the *case* of
//     the source that last set it. Identity for merging is the lowercase name.

use dpi_ai_core::json::OrderedMap;

/// An ordered, case-insensitive header list, with `Headers`' lowercasing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers {
    entries: Vec<(String, String)>,
}

impl Headers {
    /// An empty list.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a list from `(name, value)` pairs, each applied with [`Headers::set`].
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut headers = Self::new();
        for (name, value) in pairs {
            headers.set(name.as_ref(), value.as_ref());
        }
        headers
    }

    /// Sets a header, replacing every value of that name in place (`Headers.set`).
    ///
    /// The value is normalised by stripping leading and trailing HTTP whitespace, which the Fetch
    /// spec's `Headers.set` does: the Codex adapter's oracle caught `"  "` reaching the wire as `""`.
    /// A recorded value therefore never carries the spaces a caller wrote around it.
    pub fn set(&mut self, name: &str, value: &str) {
        let lowercased = name.to_ascii_lowercase();
        let value = normalize_header_value(value);
        match self
            .entries
            .iter_mut()
            .find(|(existing, _)| *existing == lowercased)
        {
            Some((_, existing)) => *existing = value,
            None => self.entries.push((lowercased, value)),
        }
    }

    /// Removes every value of `name` (`Headers.delete`).
    pub fn delete(&mut self, name: &str) {
        let lowercased = name.to_ascii_lowercase();
        self.entries.retain(|(existing, _)| *existing != lowercased);
    }

    /// The value of `name`, case-insensitively.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        let lowercased = name.to_ascii_lowercase();
        self.entries
            .iter()
            .find(|(existing, _)| *existing == lowercased)
            .map(|(_, value)| value.as_str())
    }

    /// Whether `name` is present, case-insensitively.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// The entries in the order a `Headers` object yields them: sorted by name.
    ///
    /// ECMAScript's `Headers` keeps a sorted list (the spec's "sort and combine" step), so iteration
    /// order is by name, not insertion order. That is why a recorded request from an adapter that
    /// builds a `Headers` shows `accept` before `authorization` even though the code set
    /// `User-Agent` first, while an adapter that passes a plain object keeps insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        let mut entries: Vec<&(String, String)> = self.entries.iter().collect();
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        entries
            .into_iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// The entries in insertion order, for a caller that needs to know what was set when.
    pub fn iter_insertion(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// The number of headers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the list is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The entries as a `Record<string, string>`, which is `headersToRecord`.
    #[must_use]
    pub fn to_record(&self) -> OrderedMap<String> {
        let mut record = OrderedMap::new();
        for (name, value) in self.iter() {
            record.insert(name, value.to_string());
        }
        record
    }
}

/// The Fetch spec's "normalize a header value": leading and trailing HTTP whitespace is stripped.
fn normalize_header_value(value: &str) -> String {
    value
        .trim_matches(|character| matches!(character, ' ' | '\t' | '\n' | '\r'))
        .to_string()
}

/// `providerHeadersToRecord` over any mix of full records and override maps, in source order.
///
/// `with_record` takes a `Record<string, string>` (a model's `headers`, which has no nulls) and
/// `with_overrides` takes a `Record<string, string | null>` (a caller's, where `null` removes a name).
/// The result is `None` when no source contributed a name, which is what the original returns for an
/// empty merge.
#[derive(Clone, Debug, Default)]
pub struct ProviderHeadersBuilder {
    merged: Vec<(String, String, String)>,
}

impl ProviderHeadersBuilder {
    /// A merge with no sources yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a record whose names are all present.
    pub fn with_record(&mut self, record: Option<&OrderedMap<String>>) -> &mut Self {
        let Some(record) = record else {
            return self;
        };
        for (name, value) in record.iter_in_property_order() {
            self.place(name, Some(value));
        }
        self
    }

    /// Adds an override map, where `null` removes a name.
    pub fn with_overrides(&mut self, overrides: Option<&OrderedMap<Option<String>>>) -> &mut Self {
        let Some(overrides) = overrides else {
            return self;
        };
        for (name, value) in overrides.iter_in_property_order() {
            self.place(name, value.as_ref());
        }
        self
    }

    /// The merged record, or `None` when nothing survived.
    #[must_use]
    pub fn finish(&self) -> Option<OrderedMap<String>> {
        if self.merged.is_empty() {
            return None;
        }
        let mut record = OrderedMap::new();
        for (_, name, value) in &self.merged {
            record.insert(name.clone(), value.clone());
        }
        Some(record)
    }

    /// Applies one source entry: replace in place, remove on `None`, append when new.
    fn place(&mut self, name: &str, value: Option<&String>) {
        let lowercased = name.to_lowercase();
        let position = self
            .merged
            .iter()
            .position(|(existing, _, _)| *existing == lowercased);
        match (position, value) {
            (Some(index), Some(value)) => {
                self.merged[index].1 = name.to_string();
                self.merged[index].2 = value.clone();
            }
            (Some(index), None) => {
                self.merged.remove(index);
            }
            (None, Some(value)) => {
                self.merged
                    .push((lowercased, name.to_string(), value.clone()));
            }
            // A `null` for a name nothing set is a no-op, as `Map.delete` is.
            (None, None) => {}
        }
    }
}

/// `providerHeadersToRecord` for callers with only override maps.
#[must_use]
pub fn provider_headers_to_record(
    sources: &[Option<&OrderedMap<Option<String>>>],
) -> Option<OrderedMap<String>> {
    let mut builder = ProviderHeadersBuilder::new();
    for source in sources {
        builder.with_overrides(*source);
    }
    builder.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overrides(pairs: &[(&str, Option<&str>)]) -> OrderedMap<Option<String>> {
        let mut map = OrderedMap::new();
        for (name, value) in pairs {
            map.insert(*name, value.map(str::to_string));
        }
        map
    }

    fn record(pairs: &[(&str, &str)]) -> OrderedMap<String> {
        let mut map = OrderedMap::new();
        for (name, value) in pairs {
            map.insert(*name, (*value).to_string());
        }
        map
    }

    #[test]
    fn set_replaces_in_place_and_delete_removes() {
        let mut headers = Headers::from_pairs([("b", "1"), ("A", "2"), ("content-type", "x")]);
        headers.set("x-y", "3");
        headers.delete("a");
        let entries: Vec<(&str, &str)> = headers.iter().collect();
        assert_eq!(
            entries,
            vec![("b", "1"), ("content-type", "x"), ("x-y", "3")]
        );
    }

    #[test]
    fn merging_keeps_the_last_source_case_and_drops_nulls() {
        let model = record(&[("X-Custom", "1"), ("accept", "application/json")]);
        let request = overrides(&[("Accept", Some("text/event-stream")), ("x-custom", None)]);
        let mut builder = ProviderHeadersBuilder::new();
        let merged = builder
            .with_record(Some(&model))
            .with_overrides(Some(&request))
            .finish()
            .expect("a non-empty merge");
        assert_eq!(
            serde_json::to_string(&merged).unwrap(),
            r#"{"Accept":"text/event-stream"}"#
        );
    }

    #[test]
    fn an_empty_merge_is_none() {
        assert_eq!(provider_headers_to_record(&[None, None]), None);
        let all_null = overrides(&[("x", None)]);
        assert_eq!(provider_headers_to_record(&[Some(&all_null)]), None);
    }

    #[test]
    fn a_value_loses_its_surrounding_whitespace() {
        let headers = Headers::from_pairs([("x-extra", "  "), ("x-padded", " v ")]);
        assert_eq!(headers.get("x-extra"), Some(""));
        assert_eq!(headers.get("x-padded"), Some("v"));
    }

    #[test]
    fn a_record_becomes_a_lowercased_ordered_map() {
        let headers = Headers::from_pairs([("Accept", "a"), ("X-Y", "b")]);
        assert_eq!(
            serde_json::to_string(&headers.to_record()).unwrap(),
            r#"{"accept":"a","x-y":"b"}"#
        );
    }
}
