// What one image request needs beyond its options: the transport, the hooks and the clock.
//
// The original's `generateImages` reads `options.fetch ?? globalThis.fetch` for the transport, the
// `signal`, `onPayload` and `onResponse` options for its callbacks, and `Date.now()` for the result's
// timestamp. This crate's adapters take those three as arguments instead of as option members, the
// same way `ClassifyRequest` does, so an oracle can script the transport and fix the clock without a
// socket or a real clock - which is the only way the recorded request and result can be compared byte
// for byte.

use std::sync::Arc;

use dpi_ai_core::{RequestHooks, Runtime};

use crate::http::HttpClient;

/// The transport, the caller's hooks, and the timestamp an image result carries.
#[derive(Clone)]
pub struct ImagesRequest {
    /// The client the request is sent through. Never a global, so a test can record it.
    pub http: Arc<dyn HttpClient>,
    /// `onPayload`, `onResponse` and cancellation.
    pub hooks: RequestHooks,
    /// The platform description the `User-Agent` and the SDK's own headers read.
    pub runtime: Option<Runtime>,
    /// `Date.now()` at the start of the call, in Unix milliseconds.
    pub timestamp: f64,
}

impl std::fmt::Debug for ImagesRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ImagesRequest")
            .field("hooks", &self.hooks)
            .field("runtime", &self.runtime)
            .field("timestamp", &self.timestamp)
            .finish_non_exhaustive()
    }
}

impl ImagesRequest {
    /// A request that sends through `http` with no hooks, at `timestamp`.
    #[must_use]
    pub fn new(http: Arc<dyn HttpClient>, timestamp: f64) -> Self {
        Self {
            http,
            hooks: RequestHooks::default(),
            runtime: None,
            timestamp,
        }
    }
}
