// The transport `streamProxy` posts through.
//
// `proxy.ts` calls `fetch` directly. This crate has no HTTP client and should not gain one: the
// original's `fetch` is a global the host installs, and the same is true of a Rust process. So the
// request and response *shape* is ported and the wire is a trait, exactly as `dpi-ai-core` treats its
// `RequestHooks::fetch` as an opaque handle the requesting crate defines.
//
// A caller with an HTTP client implements [`HttpTransport`] for it; a test implements it over a
// canned response, which is how the proxy oracle drives the real parsing code over recorded
// server-sent event text.

use async_trait::async_trait;

/// A request the proxy needs sent.
#[derive(Clone, Debug, PartialEq)]
pub struct HttpRequest {
    /// The absolute URL.
    pub url: String,
    /// Request headers, in the order the original sets them.
    pub headers: Vec<(String, String)>,
    /// The JSON body, as text.
    pub body: String,
}

/// What came back.
#[derive(Clone, Debug, PartialEq)]
pub struct HttpResponse {
    /// The HTTP status.
    pub status: u16,
    /// The status text, which the original includes in an error message.
    pub status_text: String,
    /// The body.
    pub body: HttpResponseBody,
}

/// A response body, in the two shapes the proxy distinguishes.
///
/// The successful path reads a byte stream and decodes it incrementally, because a server-sent event
/// line can be split across chunks and the decoder's own state matters for multi-byte characters. The
/// error path reads one JSON object. Modeling both keeps a test from having to fake a chunking layer
/// it is not exercising.
#[derive(Clone, Debug, PartialEq)]
pub enum HttpResponseBody {
    /// Body chunks, as the network delivered them. Chunk boundaries are observable: a `data:` line
    /// split across two chunks is the case the original's buffer exists for.
    Chunks(Vec<Vec<u8>>),
    /// A single JSON text, for an error response.
    Text(String),
}

impl HttpResponseBody {
    /// The whole body as UTF-8 text, lossily decoded, for an error response's JSON.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Chunks(chunks) => {
                let bytes: Vec<u8> = chunks.iter().flatten().copied().collect();
                String::from_utf8_lossy(&bytes).into_owned()
            }
            Self::Text(text) => text.clone(),
        }
    }
}

/// Why a request did not produce a response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportError {
    /// The text the proxy puts in the error assistant message.
    pub message: String,
}

impl TransportError {
    /// A failure with the message the model and the log see.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TransportError {}

/// Sends one request. A caller's HTTP client implements this.
#[async_trait]
pub trait HttpTransport: Send + Sync {
    /// Sends `request` and returns the response.
    ///
    /// A transport reports a connection failure as `Err`; a non-2xx response is `Ok`, because the
    /// original reads the error body to build its message.
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, TransportError>;
}
