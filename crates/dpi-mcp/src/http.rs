// The HTTP contract the Streamable HTTP transport talks to, and a header map that behaves like
// JavaScript's `Headers`.
//
// The original takes a `fetch` function so a caller can proxy or replace networking. The nearest
// Rust equivalent is a trait with one method, held as `Arc<dyn McpFetch>`; the transport never talks
// to a particular HTTP client. `ReqwestFetch` (feature `http`) is the default implementation, and a
// test can hand in a scripted one.
//
// Bodies are channels rather than streams to keep the dependency surface to tokio: the adapter task
// reads the real body and forwards chunks, and dropping the receiver cancels the read.

use std::collections::BTreeMap;

use tokio::sync::mpsc;

use crate::abort::AbortSignal;
use crate::error::McpError;

/// A chunk stream of a response body. `None` chunks are impossible; the channel simply ends.
pub type BodyStream = mpsc::Receiver<Result<Vec<u8>, McpError>>;

/// Order-insensitive, case-insensitive header storage with the original's lookup rules.
///
/// JavaScript's `Headers` lowercases names, so `get("Content-Type")` and `get("content-type")` are
/// the same lookup. Duplicates are kept in the order they arrived, and `get` returns the first, as
/// `Headers.get` does after combining them with `", "`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeaderMap {
    entries: Vec<(String, String)>,
}

impl HeaderMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build from pairs, lowercasing names.
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut map = Self::new();
        for (name, value) in pairs {
            map.set(name.as_ref(), value.as_ref());
        }
        map
    }

    /// Set a header, replacing every existing value of that name (`Headers.set`).
    pub fn set(&mut self, name: &str, value: &str) {
        let name = name.to_ascii_lowercase();
        self.entries.retain(|(existing, _)| *existing != name);
        self.entries.push((name, value.to_string()));
    }

    /// Add a header without removing existing values (`Headers.append`).
    pub fn append(&mut self, name: &str, value: &str) {
        self.entries
            .push((name.to_ascii_lowercase(), value.to_string()));
    }

    /// The first value of `name`, case-insensitively.
    pub fn get(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.entries
            .iter()
            .find(|(existing, _)| *existing == name)
            .map(|(_, value)| value.as_str())
    }

    /// Whether the header is present.
    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// Every value of `name`, in order.
    pub fn get_all(&self, name: &str) -> Vec<&str> {
        let name = name.to_ascii_lowercase();
        self.entries
            .iter()
            .filter(|(existing, _)| *existing == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The lowercased names, each once, sorted: the order `Headers` iterates in.
    pub fn names(&self) -> Vec<&str> {
        let mut names: BTreeMap<&str, ()> = BTreeMap::new();
        for (name, _) in &self.entries {
            names.insert(name.as_str(), ());
        }
        names.into_keys().collect()
    }
}

/// One request the transport asks `fetch` to perform.
pub struct McpHttpRequest {
    /// `GET`, `POST` or `DELETE`, the three the transport sends.
    pub method: &'static str,
    pub url: url::Url,
    pub headers: HeaderMap,
    pub body: Option<Vec<u8>>,
    /// Aborted when the sender no longer waits for the answer.
    pub signal: Option<AbortSignal>,
}

/// One response, with an optional streaming body.
pub struct McpHttpResponse {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Option<BodyStream>,
}

impl McpHttpResponse {
    pub fn is_ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Drop the body, cancelling a read in progress. What the original's `discard` does.
    pub fn discard(&mut self) {
        self.body = None;
    }
}

/// Performs HTTP requests. The original's injectable `fetch`.
#[async_trait::async_trait]
pub trait McpFetch: Send + Sync {
    async fn fetch(&self, request: McpHttpRequest) -> Result<McpHttpResponse, McpError>;
}

/// `fetch` that fails every call, for transports that should never reach the network.
pub struct NoFetch;

#[async_trait::async_trait]
impl McpFetch for NoFetch {
    async fn fetch(&self, request: McpHttpRequest) -> Result<McpHttpResponse, McpError> {
        Err(McpError::transport(format!(
            "no HTTP fetcher is configured for {} {}",
            request.method, request.url
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_lookup_ignores_case_and_admits_duplicates() {
        let mut headers = HeaderMap::new();
        headers.set("Content-Type", "application/json");
        headers.append("Set-Cookie", "a=1");
        headers.append("set-cookie", "b=2");
        assert_eq!(headers.get("content-TYPE"), Some("application/json"));
        assert_eq!(headers.get_all("SET-COOKIE"), vec!["a=1", "b=2"]);
        headers.set("set-cookie", "c=3");
        assert_eq!(headers.get_all("set-cookie"), vec!["c=3"]);
        assert_eq!(headers.names(), vec!["content-type", "set-cookie"]);
    }
}
