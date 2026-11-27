// `ProviderStreams` for every chat adapter that shares the `stream(model, context, options, request)`
// shape: `anthropic`, `openai-responses`, `mistral`, `google-generative-ai`, `google-vertex`.
//
// All five adapters take exactly that signature, so the bridge is one pattern repeated rather than
// five designs: deserialise the composed options into the adapter's own type, hand it the request
// context, return its stream. `openai-completions` has its own module because its `streamSimple`
// derives options from the transcript rather than the composed object, and that difference is worth
// its own file.
//
// What each bridge must get right, and what is not uniform:
//
//   * The options type differs per adapter, so the deserialisation target does too. Typing the seam
//     as JSON is what lets one composition feed every adapter without knowing which.
//   * `simple_options` exists per adapter and takes the estimated input tokens, so a `streamSimple`
//     bridge has to estimate from the transcript rather than reuse the composed object.
//   * The request struct is per adapter (`AnthropicRequest`, `MistralRequest`, ...) but has the same
//     four fields everywhere, so `AdapterContext` serves all of them.
//
// A bridge that swallowed a deserialisation error would send an empty options set and silently drop
// the caller's settings, so a failure here surfaces as a terminal error event instead.

use std::sync::Arc;

use pi_ai_core::stream::AssistantMessageEventStream;
use pi_ai_core::{Model, TranscriptContext};

use crate::apply_auth::ComposedRequest;
use crate::provider_registry::{ProviderStreams, StreamMember};

/// The request fields every adapter's struct carries, in its own type.
pub struct RequestParts {
    /// The client to send through.
    pub http: Arc<dyn crate::http::HttpClient>,
    /// The clock for message timestamps.
    pub clock: crate::clock::Clock,
    /// The caller's hooks.
    pub hooks: pi_ai_core::RequestHooks,
    /// The runtime description, for `User-Agent` and platform headers.
    pub runtime: Option<pi_ai_core::Runtime>,
}

impl std::fmt::Debug for RequestParts {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RequestParts")
            .field("clock", &self.clock)
            .field("runtime", &self.runtime)
            .finish_non_exhaustive()
    }
}

/// Deserialise the composed options into an adapter's own type.
///
/// `None` input is `None` output, which the adapters treat as "no options"; a malformed object is an
/// error rather than an empty options set, because an empty set would silently drop the caller's
/// settings.
fn options_of<T: serde::de::DeserializeOwned>(
    composed: &ComposedRequest,
) -> Result<Option<T>, String> {
    let Some(object) = composed.provider_options.as_ref() else {
        return Ok(None);
    };
    let text = pi_ai_core::json::JsonValue::Object(object.clone()).to_json_text();
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| format!("provider options do not fit this api: {error}"))
}

/// The adapter takes a `Context`; the facade hands a normalised `TranscriptContext`.
fn context_of(transcript: &TranscriptContext) -> pi_ai_core::context::Context {
    pi_ai_core::context::Context {
        system_prompt: None,
        messages: transcript.messages.clone(),
        tools: None,
        extra: pi_ai_core::Extra::new(),
    }
}

/// A stream that fails terminally, for an options set an adapter cannot express.
///
/// A malformed options object is the caller's mistake, so it is reported the way every other setup
/// failure is: as the stream's terminal error event, not as a thrown exception.
fn failing(
    message: String,
    model: &Model,
    _transcript: &TranscriptContext,
) -> AssistantMessageEventStream {
    crate::lazy_stream::lazy_stream(
        model,
        move || async move { Err(crate::lazy::ThrownValue::Message(message)) },
        None,
        None,
        now_millis,
    )
}

/// The wall clock in milliseconds, matching `Date.now()`.
fn now_millis() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}

/// `ProviderStreams` for `anthropic`.
#[must_use]
pub fn anthropic_streams(parts: Arc<RequestParts>) -> Arc<ProviderStreams> {
    let simple_parts = Arc::clone(&parts);
    let stream: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let options: Option<pi_ai_core::AnthropicOptions> = match options_of(&composed) {
                Ok(options) => options,
                Err(message) => return failing(message, model, transcript),
            };
            let request = crate::anthropic::AnthropicRequest {
                http: Arc::clone(&parts.http),
                clock: parts.clock.clone(),
                hooks: parts.hooks.clone(),
                runtime: parts.runtime.clone(),
                sessions: crate::anthropic::SessionState::new(),
            };
            crate::anthropic::stream(model, &context_of(transcript), options.as_ref(), &request)
        },
    );
    let stream_simple: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let estimated = crate::estimate::estimate_context_tokens(&transcript.messages).tokens;
            let options = crate::anthropic::simple_options(
                model,
                &composed.simple_options(),
                composed.api_key.clone(),
                estimated,
            );
            let request = crate::anthropic::AnthropicRequest {
                http: Arc::clone(&simple_parts.http),
                clock: simple_parts.clock.clone(),
                hooks: simple_parts.hooks.clone(),
                runtime: simple_parts.runtime.clone(),
                sessions: crate::anthropic::SessionState::new(),
            };
            crate::anthropic::stream(model, &context_of(transcript), Some(&options), &request)
        },
    );
    Arc::new(ProviderStreams {
        stream,
        stream_simple,
    })
}

/// `ProviderStreams` for `openai-responses`.
#[must_use]
pub fn openai_responses_streams(parts: Arc<RequestParts>) -> Arc<ProviderStreams> {
    let simple_parts = Arc::clone(&parts);
    let stream: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let options: Option<pi_ai_core::OpenAIResponsesOptions> = match options_of(&composed) {
                Ok(options) => options,
                Err(message) => return failing(message, model, transcript),
            };
            let request = crate::openai_responses::OpenAIResponsesRequest {
                http: Arc::clone(&parts.http),
                clock: parts.clock.clone(),
                hooks: parts.hooks.clone(),
                runtime: parts.runtime.clone(),
                wire: crate::openai_responses::WireProfile::default(),
            };
            crate::openai_responses::stream(
                model,
                &context_of(transcript),
                options.as_ref(),
                &request,
            )
        },
    );
    let stream_simple: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let estimated = crate::estimate::estimate_context_tokens(&transcript.messages).tokens;
            let mut simple = composed.simple_options();
            simple.api_key = composed.api_key.clone();
            let options = crate::openai_responses::simple_options(
                model,
                &simple,
                simple.api_key.clone(),
                estimated,
            );
            let request = crate::openai_responses::OpenAIResponsesRequest {
                http: Arc::clone(&simple_parts.http),
                clock: simple_parts.clock.clone(),
                hooks: simple_parts.hooks.clone(),
                runtime: simple_parts.runtime.clone(),
                wire: crate::openai_responses::WireProfile::default(),
            };
            crate::openai_responses::stream(
                model,
                &context_of(transcript),
                Some(&options),
                &request,
            )
        },
    );
    Arc::new(ProviderStreams {
        stream,
        stream_simple,
    })
}

/// `ProviderStreams` for `mistral`.
#[must_use]
pub fn mistral_streams(parts: Arc<RequestParts>) -> Arc<ProviderStreams> {
    let simple_parts = Arc::clone(&parts);
    let stream: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let options: Option<pi_ai_core::MistralOptions> = match options_of(&composed) {
                Ok(options) => options,
                Err(message) => return failing(message, model, transcript),
            };
            let request = crate::mistral::MistralRequest {
                http: Arc::clone(&parts.http),
                clock: parts.clock.clone(),
                hooks: parts.hooks.clone(),
                runtime: parts.runtime.clone(),
            };
            crate::mistral::stream(model, &context_of(transcript), options.as_ref(), &request)
        },
    );
    let stream_simple: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let estimated = crate::estimate::estimate_context_tokens(&transcript.messages).tokens;
            let options = crate::mistral::simple_options(
                model,
                &composed.simple_options(),
                composed.api_key.clone(),
                estimated,
            );
            let request = crate::mistral::MistralRequest {
                http: Arc::clone(&simple_parts.http),
                clock: simple_parts.clock.clone(),
                hooks: simple_parts.hooks.clone(),
                runtime: simple_parts.runtime.clone(),
            };
            crate::mistral::stream(model, &context_of(transcript), Some(&options), &request)
        },
    );
    Arc::new(ProviderStreams {
        stream,
        stream_simple,
    })
}

/// `ProviderStreams` for `google-generative-ai`.
#[must_use]
pub fn google_generative_ai_streams(parts: Arc<RequestParts>) -> Arc<ProviderStreams> {
    let simple_parts = Arc::clone(&parts);
    let stream: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let options: Option<pi_ai_core::GoogleOptions> = match options_of(&composed) {
                Ok(options) => options,
                Err(message) => return failing(message, model, transcript),
            };
            let request = crate::google_generative_ai::GoogleRequest {
                http: Arc::clone(&parts.http),
                clock: parts.clock.clone(),
                hooks: parts.hooks.clone(),
                runtime: parts.runtime.clone(),
            };
            crate::google_generative_ai::stream(
                model,
                &context_of(transcript),
                options.as_ref(),
                &request,
            )
        },
    );
    let stream_simple: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let estimated = crate::estimate::estimate_context_tokens(&transcript.messages).tokens;
            let options = crate::google_generative_ai::simple_options(
                model,
                &composed.simple_options(),
                composed.api_key.clone(),
                estimated,
            );
            let request = crate::google_generative_ai::GoogleRequest {
                http: Arc::clone(&simple_parts.http),
                clock: simple_parts.clock.clone(),
                hooks: simple_parts.hooks.clone(),
                runtime: simple_parts.runtime.clone(),
            };
            match options {
                Ok(options) => crate::google_generative_ai::stream(
                    model,
                    &context_of(transcript),
                    Some(&options),
                    &request,
                ),
                Err(message) => failing(message.to_string(), model, transcript),
            }
        },
    );
    Arc::new(ProviderStreams {
        stream,
        stream_simple,
    })
}

/// `ProviderStreams` for `google-vertex`.
#[must_use]
pub fn google_vertex_streams(parts: Arc<RequestParts>) -> Arc<ProviderStreams> {
    let simple_parts = Arc::clone(&parts);
    let stream: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let options: Option<pi_ai_core::GoogleVertexOptions> = match options_of(&composed) {
                Ok(options) => options,
                Err(message) => return failing(message, model, transcript),
            };
            let request = crate::google_vertex::GoogleVertexRequest {
                http: Arc::clone(&parts.http),
                clock: parts.clock.clone(),
                hooks: parts.hooks.clone(),
                runtime: parts.runtime.clone(),
            };
            crate::google_vertex::stream(model, &context_of(transcript), options.as_ref(), &request)
        },
    );
    let stream_simple: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let options = crate::google_vertex::simple_options(
                model,
                &composed.simple_options(),
                crate::estimate::estimate_context_tokens(&transcript.messages).tokens,
            );
            let request = crate::google_vertex::GoogleVertexRequest {
                http: Arc::clone(&simple_parts.http),
                clock: simple_parts.clock.clone(),
                hooks: simple_parts.hooks.clone(),
                runtime: simple_parts.runtime.clone(),
            };
            match options {
                Ok(options) => crate::google_vertex::stream(
                    model,
                    &context_of(transcript),
                    Some(&options),
                    &request,
                ),
                Err(message) => failing(message.to_string(), model, transcript),
            }
        },
    );
    Arc::new(ProviderStreams {
        stream,
        stream_simple,
    })
}
