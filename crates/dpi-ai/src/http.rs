// The HTTP contract every provider talks to, and the reference client.
//
// The original passes `options.fetch ?? globalThis.fetch` straight through to each adapter, so a
// caller can replace networking with a mock, a proxy, or an `undici` dispatcher without the adapter
// knowing. The nearest Rust shape is a trait with one method; an adapter takes `&dyn HttpClient` and
// never names a client crate.
//
// ## Why the body is a channel
//
// A provider must forward each server-sent event as it arrives: a `text_delta` reaches the UI while
// the response is still being written. `fetch`'s `response.body` is a `ReadableStream`, and the Rust
// equivalent that keeps the same incrementality is a channel of byte chunks: the client task reads
// the socket and sends each chunk, and the provider feeds chunks to [`crate::sse::SseDecoder`] as
// they land. Buffering the whole body first would parse the identical events and then deliver them
// all at once, which is not the behaviour the port exists to reproduce (and would deadlock a
// response that never ends, such as a long-lived completion).
//
// Dropping the receiver cancels the read: the sender's `send` fails and the client task stops.
//
// ## Cancellation
//
// `AbortSignal` is `dpi_ai_core::CancelToken`, which is a one-way flag. A request carries it, and
// [`crate::retry`] and the streaming loop poll it between chunks. A blocking client that wants to
// interrupt a read uses [`HttpRequest::timeout`] and the token; the reference client checks both.

use std::time::Duration;

use dpi_ai_core::CancelToken;
use dpi_ai_core::json::OrderedMap;
use tokio::sync::mpsc;

use crate::headers::Headers;

/// A chunk stream of a response body. The channel closing ends the body.
pub type BodyStream = mpsc::Receiver<Result<Vec<u8>, HttpError>>;

/// A failed request, at the transport level or as a non-2xx status.
///
/// The original throws the client's own error (`TypeError: fetch failed`, an SDK error). The
/// distinction that reaches a caller is *where* the failure happened: a transport error has no
/// status and is always retryable, a status error carries the response the server sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpError {
    /// The request never produced a response: DNS, connect, TLS, or a timeout.
    Transport(String),
    /// The caller cancelled the request.
    Aborted,
    /// A non-2xx response. The body has already been read, because the message a caller sees is
    /// built from it.
    Status {
        /// The status code.
        status: u16,
        /// The status text, which may be empty.
        status_text: String,
        /// The headers, needed for the retry policy (`x-should-retry`, `retry-after`).
        headers: Headers,
        /// The body text.
        body: String,
    },
}

impl HttpError {
    /// The message the original's `error.message` would carry, before any provider formatting.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Transport(message) => message.clone(),
            Self::Aborted => "Request aborted".to_string(),
            Self::Status {
                status,
                status_text,
                ..
            } => {
                if status_text.is_empty() {
                    format!("Request failed with status {status}")
                } else {
                    status_text.clone()
                }
            }
        }
    }

    /// The HTTP status, when the failure was a response.
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// The response headers, when the failure was a response.
    #[must_use]
    pub fn headers(&self) -> Option<&Headers> {
        match self {
            Self::Status { headers, .. } => Some(headers),
            _ => None,
        }
    }
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for HttpError {}

/// A request, in the shape a `fetch(url, init)` call has.
///
/// `headers` is the wire record — name case and order preserved — because that record is the
/// contract a server sees and what a recording compares. A transport lowercases names internally,
/// as HTTP requires, without changing the record.
#[derive(Clone, Debug)]
pub struct HttpRequest {
    /// The absolute URL. Query parameters are already applied.
    pub url: String,
    /// `"POST"` for every provider here.
    pub method: String,
    /// The request headers, merged, in wire order.
    pub headers: OrderedMap<String>,
    /// The request body, already serialised.
    ///
    /// Exactly one of `body` and `body_bytes` is set; `body` stays empty when a provider sends
    /// bytes. Every adapter but the Codex Responses one sends text, so the text field is the one a
    /// caller reads, and `body_bytes` exists for the zstd-compressed body that adapter sends.
    pub body: String,
    /// A body that is not text, already encoded.
    ///
    /// `api/openai-codex-responses.ts` compresses its request body with `zlib.zstdCompressSync` and
    /// sends the resulting bytes under `content-encoding: zstd`. Those bytes are not UTF-8, so they
    /// cannot travel in [`HttpRequest::body`]; a client must send these bytes verbatim when they are
    /// present, and never re-encode them.
    pub body_bytes: Option<Vec<u8>>,
    /// A deadline covering the wait for response headers, when the caller set one.
    pub timeout: Option<Duration>,
    /// The caller's cancellation flag.
    pub cancel: Option<CancelToken>,
}

impl HttpRequest {
    /// A `POST` with the given URL, headers and body.
    #[must_use]
    pub fn post(
        url: impl Into<String>,
        headers: OrderedMap<String>,
        body: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            method: "POST".to_string(),
            headers,
            body: body.into(),
            body_bytes: None,
            timeout: None,
            cancel: None,
        }
    }

    /// The bytes a client must send: `body_bytes` when the provider supplied them, else the text.
    #[must_use]
    pub fn payload(&self) -> &[u8] {
        match &self.body_bytes {
            Some(bytes) => bytes,
            None => self.body.as_bytes(),
        }
    }
}

/// A response whose body is still arriving.
#[derive(Debug)]
pub struct HttpResponse {
    /// The status code.
    pub status: u16,
    /// The status text, as the server sent it. Empty when the client had none.
    pub status_text: String,
    /// The response headers, lowercased names.
    pub headers: Headers,
    /// The body chunks, in order.
    pub body: BodyStream,
}

impl HttpResponse {
    /// Whether the status is 2xx, which is `response.ok`.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// The `fetch` contract.
///
/// Object-safe and async, so an adapter takes `&dyn HttpClient` and a caller can hand in a scripted
/// implementation for a test or a real client in production.
#[async_trait::async_trait]
pub trait HttpClient: Send + Sync {
    /// Sends a request and returns a response whose body is still arriving.
    ///
    /// A non-2xx status is *not* an error here, matching `fetch`: the adapter decides how to report
    /// it, and reads the body to build the message.
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError>;
}

/// A client that refuses every request, for a caller that only wants to build payloads.
#[derive(Debug, Default)]
pub struct NoHttpClient;

#[async_trait::async_trait]
impl HttpClient for NoHttpClient {
    async fn send(&self, _request: HttpRequest) -> Result<HttpResponse, HttpError> {
        Err(HttpError::Transport(
            "no HTTP client was supplied for this request".to_string(),
        ))
    }
}

#[cfg(feature = "http")]
mod reference {
    use super::{HttpClient, HttpError, HttpRequest, HttpResponse};
    use crate::headers::Headers;
    use dpi_ai_core::CancelToken;
    use tokio::sync::mpsc;

    /// The reference client: reqwest with a streaming body.
    ///
    /// `Response::chunk()` is why the workspace enables reqwest's `stream` feature: it yields the
    /// next piece of the body as it arrives, so a provider's SSE loop sees the same incremental
    /// delivery a `fetch` body reader does. The alternative - `bytes()` - would hold the whole reply
    /// until the connection closed, which for a streaming completion is not until the very end.
    #[derive(Clone, Debug)]
    pub struct ReqwestClient {
        client: reqwest::Client,
    }

    impl ReqwestClient {
        /// A client with a pooled connection and no built-in retry: retries are the adapter's,
        /// because they must be interruptible and are policy, not transport.
        #[must_use]
        pub fn new() -> Self {
            Self {
                client: reqwest::Client::builder()
                    .build()
                    .expect("a reqwest client builds"),
            }
        }

        /// Wraps a caller's client, for a caller that configures proxies or TLS itself.
        #[must_use]
        pub fn with_client(client: reqwest::Client) -> Self {
            Self { client }
        }
    }

    impl Default for ReqwestClient {
        fn default() -> Self {
            Self::new()
        }
    }

    fn transport_error(error: reqwest::Error) -> HttpError {
        // The original's `fetch` surfaces `TypeError: fetch failed` with the real reason in `cause`.
        // reqwest already carries the deepest reason in its message, so no cause walk is needed.
        HttpError::Transport(error.to_string())
    }

    #[async_trait::async_trait]
    impl HttpClient for ReqwestClient {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
            if request
                .cancel
                .as_ref()
                .is_some_and(CancelToken::is_cancelled)
            {
                return Err(HttpError::Aborted);
            }
            let method = reqwest::Method::from_bytes(request.method.as_bytes())
                .map_err(|error| HttpError::Transport(error.to_string()))?;
            let mut builder = self.client.request(method, &request.url);
            let mut headers = reqwest::header::HeaderMap::new();
            for (name, value) in request.headers.iter() {
                let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                    .map_err(|error| HttpError::Transport(error.to_string()))?;
                let value = reqwest::header::HeaderValue::from_str(value)
                    .map_err(|error| HttpError::Transport(error.to_string()))?;
                headers.append(name, value);
            }
            builder = builder.headers(headers);
            builder = match request.body_bytes.clone() {
                Some(bytes) => builder.body(bytes),
                None => builder.body(request.body),
            };
            if let Some(timeout) = request.timeout {
                builder = builder.timeout(timeout);
            }
            let response = match builder.send().await {
                Ok(response) => response,
                Err(error) => {
                    if request
                        .cancel
                        .as_ref()
                        .is_some_and(CancelToken::is_cancelled)
                    {
                        return Err(HttpError::Aborted);
                    }
                    return Err(transport_error(error));
                }
            };

            let status = response.status().as_u16();
            let status_text = response
                .status()
                .canonical_reason()
                .unwrap_or_default()
                .to_string();
            let mut response_headers = Headers::new();
            for (name, value) in response.headers() {
                if let Ok(value) = value.to_str() {
                    response_headers.set(name.as_str(), value);
                }
            }

            let (sender, receiver) = mpsc::channel(16);
            let cancel = request.cancel.clone();
            let mut response = response;
            tokio::spawn(async move {
                loop {
                    if cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                        let _ = sender.send(Err(HttpError::Aborted)).await;
                        return;
                    }
                    match response.chunk().await {
                        Ok(Some(chunk)) => {
                            if sender.send(Ok(chunk.to_vec())).await.is_err() {
                                return;
                            }
                        }
                        Ok(None) => return,
                        Err(error) => {
                            let _ = sender.send(Err(transport_error(error))).await;
                            return;
                        }
                    }
                }
            });

            Ok(HttpResponse {
                status,
                status_text,
                headers: response_headers,
                body: receiver,
            })
        }
    }
}

#[cfg(feature = "http")]
pub use reference::ReqwestClient;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_error_reports_its_status_and_headers() {
        let error = HttpError::Status {
            status: 429,
            status_text: "Too Many Requests".to_string(),
            headers: Headers::from_pairs([("retry-after", "1")]),
            body: "slow down".to_string(),
        };
        assert_eq!(error.status(), Some(429));
        assert_eq!(error.message(), "Too Many Requests");
        assert_eq!(
            error.headers().and_then(|h| h.get("retry-after")),
            Some("1")
        );
    }

    #[test]
    fn a_transport_error_has_no_status() {
        let error = HttpError::Transport("dns".to_string());
        assert_eq!(error.status(), None);
        assert_eq!(error.message(), "dns");
    }

    #[test]
    fn ok_is_the_2xx_range() {
        let make = |status| HttpResponse {
            status,
            status_text: String::new(),
            headers: Headers::new(),
            body: mpsc::channel(1).1,
        };
        assert!(make(200).is_ok());
        assert!(make(299).is_ok());
        assert!(!make(300).is_ok());
        assert!(!make(199).is_ok());
    }
}
