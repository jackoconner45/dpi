// A `Provider` built from the real `openai-completions` adapter.
//
// This closes the loop the last few turns were building towards: a model, a credential, and a
// registry entry produce an actual HTTP request through `openai_completions::stream`. Before this,
// `Models.stream` reached only test doubles, so the composition and dispatch code was exercised but
// nothing downstream of it was.
//
// The bridge is thin on purpose. All the behaviour lives in the pieces it joins:
//
//   `models_facade::stream`  -> normalise transcript, guards, auth, compose
//   `provider_registry`      -> route by api, refuse a missing implementation
//   `openai_completions`     -> build and send the request, decode the event stream
//
// What this adds, and what is worth pinning, is the **seam**: which options the adapter receives.
// The measured rule is that the composed members win over the caller's provider options
// (`{...providerOptions, apiKey, headers, env, identity}`), so a bridge that passed the caller's
// object through unchanged would send the wrong key whenever the auth resolved one.
//
// `streamSimple` is the original's shortcut: it derives the options from the model and the
// transcript rather than taking a fully-formed option set, so it is a different construction and is
// built here as one.

use std::sync::Arc;

use pi_ai_core::{Model, TranscriptContext};

use crate::apply_auth::{ComposedRequest, compose_request};
use crate::auth::AuthResult;
use crate::openai_completions::{self, OpenAICompletionsRequest};
use crate::provider_registry::{ProviderStreams, StreamMember};

/// The fixed pieces an adapter needs for any request: the HTTP client, the clock, and hooks.
///
/// Held per provider rather than per request because they describe the environment, not the call.
pub struct AdapterContext {
    /// The client to send through.
    pub http: Arc<dyn crate::http::HttpClient>,
    /// The clock for message timestamps.
    pub clock: crate::clock::Clock,
    /// The caller's hooks.
    pub hooks: pi_ai_core::RequestHooks,
    /// The runtime description, for `User-Agent` and platform headers.
    pub runtime: Option<pi_ai_core::Runtime>,
}

impl std::fmt::Debug for AdapterContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AdapterContext")
            .field("clock", &self.clock)
            .field("runtime", &self.runtime)
            .finish_non_exhaustive()
    }
}

impl AdapterContext {
    /// The request the adapter takes.
    fn request(&self) -> OpenAICompletionsRequest {
        OpenAICompletionsRequest {
            http: Arc::clone(&self.http),
            clock: self.clock.clone(),
            hooks: self.hooks.clone(),
            runtime: self.runtime.clone(),
        }
    }
}

/// `ProviderStreams` for the openai-completions api.
///
/// `stream` sends the composed options as given. `streamSimple` derives them from the transcript,
/// which is the original's division: the simple entry point exists so a caller can hand a transcript
/// and a few knobs and get sensible options back.
#[must_use]
pub fn openai_completions_streams(context: Arc<AdapterContext>) -> Arc<ProviderStreams> {
    let simple_context = Arc::clone(&context);
    let stream: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            // The composed options are api-typed at the seam and deserialised here, so this adapter
            // reads exactly the fields it knows and ignores the rest.
            let options = composed.completions_options();
            openai_completions::stream(
                model,
                &context_transcript(transcript),
                options.as_ref(),
                &context.request(),
            )
        },
    );
    let stream_simple: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            // The simple path rebuilds the options from the model and the transcript, so the
            // estimate comes from the same source the original uses. The composed key and headers
            // still apply: they are the caller's, not the model's.
            let estimated = crate::estimate::estimate_context_tokens(&transcript.messages).tokens;
            let simple = composed.simple_options();
            let mut options = openai_completions::simple_options(
                model,
                &simple,
                composed.api_key.clone(),
                estimated,
            );
            // The composed header and env layers overlay whatever the model-derived options carried,
            // which is the same precedence the full path applies.
            options.headers = composed.headers.clone();
            options.env = composed.env.clone();
            options.identity = composed.identity.clone();
            openai_completions::stream(
                model,
                &context_transcript(transcript),
                Some(&options),
                &simple_context.request(),
            )
        },
    );
    Arc::new(ProviderStreams {
        stream,
        stream_simple,
    })
}

/// The adapter takes a `Context`; the facade hands a normalised `TranscriptContext`.
///
/// The transcript is already resolved, so this only restates it in the shape the adapter's builder
/// reads. Converting rather than re-normalising keeps the mid-conversation system-message handling
/// from running twice.
fn context_transcript(transcript: &TranscriptContext) -> pi_ai_core::context::Context {
    pi_ai_core::context::Context {
        system_prompt: None,
        messages: transcript.messages.clone(),
        tools: None,
        extra: pi_ai_core::Extra::new(),
    }
}

impl ComposedRequest {
    /// The `SimpleStreamOptions` the composed request implies.
    ///
    /// Only the members a caller can set are carried; the model-derived ones (`maxTokens`,
    /// `samplingParams`) come from the model and the transcript inside `simple_options`, which is
    /// where the original computes them.
    #[must_use]
    pub fn simple_options(&self) -> pi_ai_core::SimpleStreamOptions {
        pi_ai_core::SimpleStreamOptions {
            api_key: self.api_key.clone(),
            headers: self.headers.clone(),
            env: self.env.clone().map(|env| {
                env.iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect()
            }),
            identity: self.identity.clone(),
            ..Default::default()
        }
    }
}

impl ComposedRequest {
    /// The composed options as this adapter reads them.
    ///
    /// `None` when the caller supplied no options at all, so an adapter distinguishes "no options"
    /// from "options that happen to be empty" - which matters because the original passes
    /// `options | undefined` through rather than an empty object.
    #[must_use]
    pub fn completions_options(&self) -> Option<pi_ai_core::OpenAICompletionsOptions> {
        let object = self.provider_options.as_ref()?;
        let text = pi_ai_core::json::JsonValue::Object(object.clone()).to_json_text();
        serde_json::from_str(&text).ok()
    }
}

/// A composed request for a provider that already resolved auth, for a caller building one by hand.
///
/// Exists so a bridge and a test construct the request the same way rather than each filling fields.
pub fn composed_from_auth(
    model: &Model,
    auth: &AuthResult,
    options: &crate::apply_auth::CallerOptions,
) -> Result<ComposedRequest, crate::auth::ModelsError> {
    compose_request(
        &pi_ai_core::AnyModel::Chat(model.clone()),
        auth,
        None,
        options,
    )
}
