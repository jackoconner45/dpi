//! The provider HTTP layer of `@earendil-works/pi-ai`, ported to Rust.
//!
//! `packages/ai/src/api/` is one adapter per provider transport. Each adapter turns a transcript and
//! an option struct into one HTTP request, streams the response, and pushes the original's
//! `AssistantMessageEvent` sequence. The request *is* the contract: a URL, a header list and a body
//! a real API sees, so a port that differs in one derived field sends a different prompt.
//!
//! This crate is the shared plumbing those adapters sit on, plus the adapters themselves:
//!
//!   * [`http`] - the `fetch` contract. An adapter takes `&dyn HttpClient` and never names a client
//!     crate, so a test scripts the transport and records the exact request.
//!   * [`sse`] - the server-sent-event decoder every streaming provider shares, including the
//!     chunk-boundary rules a naive decoder gets wrong.
//!   * [`headers`] - `Headers` semantics and the provider header merger.
//!   * [`js`] - the JavaScript string semantics the request path relies on (UTF-16 `length`,
//!     `slice`, `trim`).
//!   * [`retry`] - the OpenAI/Anthropic SDK retry policy, interruptible.
//!   * [`error_body`] - normalising a provider error into the message a caller reads.
//!   * [`identity`] - the identity headers a request carries, from `pi-ai-core`'s identity data.
//!
//! The message model, the option structs, the event stream and the JSON types are
//! [`pi_ai_core`]'s; nothing about them is repeated here.
//!
//! ## Why the transport is a trait
//!
//! The original takes `options.fetch ?? globalThis.fetch`, which is how its own tests record
//! requests. A trait with one async method is the Rust equivalent, and [`http::ReqwestClient`]
//! (feature `http`) is the reference implementation. Because an adapter only ever calls
//! `HttpClient::send`, the oracle can hand it a scripted client and record the request byte for
//! byte without a socket.
//!
//! ## Why the response body is a channel
//!
//! A streaming response must reach the consumer as it arrives: a `text_delta` is rendered while the
//! model is still writing. `http::BodyStream` is a channel of byte chunks, so the SSE decoder sees
//! the same incremental delivery a `fetch` body reader gives. Buffering the body first would parse
//! identical events and deliver them all at once, and would never deliver anything for a response
//! that stays open.
//!
//! ## Known deviations
//!
//! Each is a real difference, and each is stated where it occurs:
//!
//!   * **Callbacks are not data.** `onPayload`/`onResponse`/`onProviderStreamEvent`/`signal` are
//!     [`pi_ai_core::RequestHooks`], not struct members. An adapter takes them alongside its options.
//!   * **The clock is injected.** `Date.now()` and `performance.now()` become a
//!     [`clock::Clock`], so a request body and a message timestamp are reproducible in a test.
//!   * **`fetch` is a trait, not a global.** See [`http`].

#![deny(unsafe_code)]

/// The Anthropic Messages adapter: `api/anthropic-messages.ts`.
pub mod anthropic;
/// Credentials, provider auth, and the resolution rules a request path applies.
pub mod apply_auth;
pub mod auth;
pub mod bedrock_capabilities;
/// The Azure endpoint rules: which base URL and API version a request resolves.
pub mod azure_openai_config;
/// The Azure OpenAI Responses adapter: the shared Responses wire with Azure's URL, key and order.
pub mod azure_openai_responses;
/// The clocks a request path reads, injected so a body and a timestamp are reproducible.
pub mod clock;
pub mod codex_retry;
/// Strict-mode JSON Schema rewriting, and the hash a provider derives an id with.
pub mod constrained_sampling;
/// Normalising a provider's thrown error into the message a caller reads.
pub mod dispatch;
pub mod error_body;
pub mod estimate;
/// The Gemini (Generative Language API) adapter.
pub mod google_generative_ai;
/// The `Google` request/response conversion both Google adapters share.
pub mod google_shared;
/// The Vertex AI adapter.
pub mod google_vertex;
/// `Headers` and the provider header merger.
pub mod headers;
/// The `fetch` contract and the reference reqwest client.
pub mod http;
/// The identity headers a request carries.
pub mod identity;
/// The JavaScript string semantics the request path depends on.
pub mod js;
pub mod lazy;
pub mod lazy_stream;
pub mod llama_cpp_classify;
/// The Mistral chat-completions adapter.
pub mod mistral;
/// The model helpers a request path reads: cost, thinking levels, base options.
pub mod models;
pub mod models_facade;
pub mod models_registry;
pub mod models_store;
/// The OpenAI chat-completions adapter.
pub mod openai_completions;
pub mod openai_completions_provider;
pub mod openai_decisions;
/// The OpenAI Responses adapter.
pub mod openai_responses;
/// The `openai` SDK's request construction, shared by the OpenAI adapters.
pub mod openai_sdk;
/// The pi-messages gateway adapter.
pub mod openrouter_cost;
pub mod pi_decision;
pub mod pi_messages;
pub mod provider_bridges;
pub mod provider_registry;
/// The OpenAI/Anthropic SDK retry policy, interruptible.
pub mod retry;
/// The server-sent-event decoder.
pub mod sse;
/// Awaiting events on the shared stream, for a consumer that reads while a producer works.
pub mod stream;
pub mod system_one;
/// The message transformations every provider applies before building a request.
pub mod transform_messages;

pub use clock::{Clock, FixedClock};
pub use error_body::{
    MAX_PROVIDER_ERROR_BODY_CHARS, NormalizedProviderError, format_provider_error,
    normalize_provider_error, truncate_error_text,
};
pub use headers::{Headers, provider_headers_to_record};
pub use http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse, NoHttpClient};
pub use retry::{Jitter, ProviderRetryOptions, RecordingSleeper, Sleeper, retry_provider_request};
pub use sse::{ServerSentEvent, SseDecoder};
pub use stream::{collect_events, next_event};
