// The Codex Responses adapter: `api/openai-codex-responses.ts`.
//
// The Codex backend speaks the Responses wire but the adapter reaches it without the `openai` SDK: it
// resolves its own URL (`<base>/codex/responses`), builds a `Headers`, reads the ChatGPT account id
// out of the JWT, and has two transports. What this module therefore owns is exactly what the plain
// `openai-responses` adapter does not:
//
//   * **The request.** The body is Codex's own object literal (`store: false`, `stream: true`,
//     `text.verbosity`, `include`, `prompt_cache_key`, `phase`-carrying tool calls) and the SSE body
//     is zstd-compressed. The transcript rendering and the event machine are the *shared* ones, so a
//     replayed item or a `text_delta` cannot differ between the two adapters.
//   * **The WebSocket transport**, which the adapter prefers: a cached socket per session and
//     account, a continuation delta, retries for two server-side conditions, and a fallback to SSE
//     that is remembered for the rest of the session.
//   * **The Codex event vocabulary** (`response.done`, `error`, `response.failed`) and the service
//     tier resolution.
//
// ## Where this port differs
//
//   * **The socket is a trait.** `globalThis.WebSocket` is [`websocket::WebSocketTransport`], which is
//     how the original's own tests replace the transport; the reference implementation is
//     [`websocket::TungsteniteTransport`].
//   * **The session-resource cleanup is registered lazily.** `session_resources.rs` is ported, and
//     the release that caches a socket registers [`close_openai_codex_websocket_sessions`] once,
//     the way the original registers it at module load; a host may also call it directly.
//   * **A failing `onProviderStreamEvent` cannot be observed.** The original wraps a thrown callback
//     in `ProviderStreamEventCallbackError` so it is not retried on another transport. A Rust callback
//     returns `()`, so that class exists only in the error enum's vocabulary.
//   * **The zstd fallback is narrower.** `zlib.zstdCompressSync` is absent in a browser build, which
//     is why the original can send plain JSON; this crate always has a compressor, so only a
//     compression error falls back. The bytes are the contract, so the suite records the
//     decompressed text next to the compressed body.
//   * **The JWT payload is decoded from standard base64 only**, as `atob` is: a url-safe token fails
//     the way an unreadable one does.
//   * **A malformed JSON payload's reason text is the port's.** The original's is V8's `JSON.parse`
//     message; the `Invalid Codex SSE/WebSocket JSON: ` prefix is the part that is asserted.

pub mod errors;
pub mod websocket;

mod compress;
mod events;
mod request;
mod sse;
mod stats;
mod transport;

use std::sync::Arc;

use dpi_ai_core::provider_options::{CodexReasoningEffort, CodexToolChoice};
use dpi_ai_core::{
    Model, ModelThinkingLevel, OpenAICodexResponsesOptions, SimpleStreamOptions, ToolChoice,
    TranscriptContext,
};

use crate::apply_auth::ComposedRequest;
use crate::provider_bridges::{RequestParts, context_of, failing, options_of};
use crate::provider_registry::{ProviderStreams, StreamMember};

pub use errors::CodexError;
pub use stats::{
    WebSocketDebugStats, get_openai_codex_websocket_debug_stats,
    reset_openai_codex_websocket_debug_stats,
};
pub use transport::{CodexRequest, stream};
pub use websocket::{
    DEFAULT_WEBSOCKET_CONNECT_TIMEOUT_MS, SESSION_WEBSOCKET_CACHE_TTL_MS,
    SESSION_WEBSOCKET_MAX_AGE_MS, TungsteniteTransport, WebSocketConnectRequest,
    WebSocketConnection, WebSocketTransport, close_openai_codex_websocket_sessions,
};

/// The wire name of this API, as `Model.api` carries it.
pub const API: &str = "openai-codex-responses";

/// `streamSimple`: the neutral options mapped onto the Codex fields.
///
/// The original throws when no key is supplied, before it builds anything, which is why this returns
/// a `Result` rather than deferring the failure to the stream.
///
/// # Errors
///
/// `No API key for provider: <provider>` when the options carry none.
pub fn simple_options(
    model: &Model,
    options: &SimpleStreamOptions,
    api_key: Option<String>,
    estimated_input_tokens: f64,
) -> Result<OpenAICodexResponsesOptions, String> {
    let Some(api_key) = api_key else {
        return Err(format!(
            "No API key for provider: {}",
            model.provider.as_str()
        ));
    };
    let base = crate::models::build_base_options(
        model,
        estimated_input_tokens,
        Some(options),
        Some(api_key),
    );
    // `clampedReasoning !== "off" ? clampedReasoning : model.reasoning ? "none" : undefined`: off is
    // sent as effort `none` so that switching to it keeps the prompt cache.
    let clamped = match options.reasoning {
        Some(level) => crate::models::clamp_thinking_level(
            model,
            crate::models::as_model_thinking_level(level),
        ),
        None => ModelThinkingLevel::Off,
    };
    let reasoning_effort = if clamped != ModelThinkingLevel::Off {
        Some(codex_effort(clamped))
    } else if model.reasoning {
        Some(CodexReasoningEffort::None)
    } else {
        None
    };
    Ok(OpenAICodexResponsesOptions {
        api_key: base.api_key,
        env: base.env,
        headers: base.headers,
        identity: base.identity,
        timeout_ms: base.timeout_ms,
        max_retries: base.max_retries,
        max_retry_delay_ms: base.max_retry_delay_ms,
        temperature: base.temperature,
        sampling_params: base.sampling_params,
        max_tokens: base.max_tokens,
        transport: base.transport,
        cache_retention: base.cache_retention,
        session_id: base.session_id,
        disable_continuation: base.disable_continuation,
        websocket_connect_timeout_ms: base.websocket_connect_timeout_ms,
        metadata: base.metadata,
        reasoning_effort,
        reasoning_summary: None,
        service_tier: None,
        text_verbosity: None,
        tool_choice: options.tool_choice.map(|choice| match choice {
            ToolChoice::None => CodexToolChoice::None,
            ToolChoice::Auto => CodexToolChoice::Auto,
        }),
        extra: dpi_ai_core::Extra::new(),
    })
}

/// `ProviderStreams` for `openai-codex-responses`.
///
/// The adapter is reached through the same seams every bridge supplies, plus the two members only the
/// Codex request carries for the socket transport. A bridge has no socket, so `websocket` is `None`
/// and the adapter takes its documented fallback: it records the transport diagnostic and sends the
/// request over SSE. That is exactly what `BuiltinTransport::default()` gives the adapter on the
/// built-in catalog path, so an extension request and a session request agree. A host that owns a
/// socket builds the [`CodexRequest`] itself, as `providers_all` does.
#[must_use]
pub fn codex_streams(parts: Arc<RequestParts>) -> Arc<ProviderStreams> {
    let simple_parts = Arc::clone(&parts);
    let stream: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let options: Option<OpenAICodexResponsesOptions> = match options_of(&composed) {
                Ok(options) => options,
                Err(message) => return failing(message, model, transcript),
            };
            let request = request_for(&parts);
            crate::codex::stream(model, &context_of(transcript), options.as_ref(), &request)
        },
    );
    let stream_simple: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let options = simple_options(
                model,
                &composed.simple_options(),
                composed.api_key.clone(),
                crate::estimate::estimate_context_tokens(&transcript.messages).tokens,
            );
            let options = match options {
                Ok(options) => options,
                Err(message) => return failing(message, model, transcript),
            };
            let request = request_for(&simple_parts);
            crate::codex::stream(model, &context_of(transcript), Some(&options), &request)
        },
    );
    Arc::new(ProviderStreams {
        stream,
        stream_simple,
    })
}

/// The request a bridge hands the adapter.
///
/// `websocket: None` is a runtime without one: the adapter reports the transport failure as a
/// diagnostic and answers over SSE, which is the same shape `BuiltinTransport::default()` produces.
fn request_for(parts: &RequestParts) -> CodexRequest {
    CodexRequest {
        http: Arc::clone(&parts.http),
        websocket: None,
        clock: parts.clock.clone(),
        hooks: parts.hooks.clone(),
        runtime: parts.runtime.clone(),
        sleeper: Arc::new(crate::retry::TokioSleeper),
    }
}

/// The Codex effort for a clamped thinking level.
fn codex_effort(level: ModelThinkingLevel) -> CodexReasoningEffort {
    match level {
        ModelThinkingLevel::Off => CodexReasoningEffort::None,
        ModelThinkingLevel::Minimal => CodexReasoningEffort::Minimal,
        ModelThinkingLevel::Low => CodexReasoningEffort::Low,
        ModelThinkingLevel::Medium => CodexReasoningEffort::Medium,
        ModelThinkingLevel::High => CodexReasoningEffort::High,
        ModelThinkingLevel::Xhigh => CodexReasoningEffort::Xhigh,
        ModelThinkingLevel::Max => CodexReasoningEffort::Max,
    }
}
