// The `Models` facade's stream assembly: `ModelsImpl.stream` / `streamSimple` from `models.ts`.
//
// Every piece of the path already exists - `resolve_provider_auth` (the precedence rule),
// `compose_request` (option composition), `require_chat_model`/`require_provider` (the guards), and
// `lazy_stream` (return-now, set-up-behind). This module is the order they are applied in, which is
// the part a caller can observe:
//
//   1. **The transcript is normalised first, synchronously**, before the stream is returned. The
//      provider is handed a `TranscriptContext`, never the caller's raw `Context`.
//   2. **The guards run inside the setup closure**, not at the call, so an unknown provider or a
//      non-chat model becomes a terminal `error` event rather than a thrown exception. The type is
//      asserted before the provider lookup, which is why a non-chat model from an unknown provider
//      reports the type - measured on the dispatch work as `"Model p/m is not a chat model"`.
//   3. **Auth resolves, then options compose, then the provider's own stream runs**, in that order,
//      so a resolution failure never reaches the provider.
//   4. **An unconfigured provider refuses with `Provider is not configured: p`** instead of
//      dispatching with no credentials.
//
// Deliberately not ported: `observeModelRequest`, the telemetry observer (metrics instruments,
// spans, per-adapter instrument caches). It is a separate subsystem and this path does not depend on
// it - `lazy_stream` takes the observer as an optional argument, so it can be supplied without
// changing this order. Recorded rather than silently omitted: a port that ships without telemetry
// and does not say so looks complete and is not.

use std::sync::Arc;

use pi_ai_core::Model;
use pi_ai_core::context::Context;
use pi_ai_core::stream::AssistantMessageEventStream;
use pi_ai_core::transcript::normalize_context;

use crate::apply_auth::{CallerOptions, ComposedRequest, compose_request, unconfigured};
use crate::auth::{
    AuthContext, AuthResolutionOverrides, AuthResult, AuthTarget, CredentialStore, ModelsError,
    ProviderAuth, get_auth,
};
use crate::dispatch::{DispatchError, require_chat_model};
use crate::lazy::ThrownValue;
use crate::lazy_stream::{LazySource, LazyStreamObserver, lazy_stream};

/// A provider's stream function: one request, from a normalised transcript.
pub type StreamFn = Arc<
    dyn Fn(&Model, &pi_ai_core::TranscriptContext, &ComposedRequest) -> AssistantMessageEventStream
        + Send
        + Sync,
>;

/// One provider as the facade needs it.
pub struct FacadeProvider {
    /// The provider id models are keyed by.
    pub id: String,
    /// Its auth semantics. Always present in the original, even for a keyless local server.
    pub auth: ProviderAuth,
    /// `stream`.
    pub stream: Option<StreamFn>,
    /// `streamSimple`.
    pub stream_simple: Option<StreamFn>,
}

impl std::fmt::Debug for FacadeProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FacadeProvider")
            .field("id", &self.id)
            .field("stream", &self.stream.is_some())
            .field("stream_simple", &self.stream_simple.is_some())
            .finish()
    }
}

/// A registry lookup: the provider for an id, or `None` when it is not registered.
pub type ProviderLookup = Arc<dyn Fn(&str) -> Option<Arc<FacadeProvider>> + Send + Sync>;

/// What one request needs: the registry, the store, and the ambient context.
///
/// Held as `Arc`s because the setup closure runs on a task that outlives the call.
#[derive(Clone)]
pub struct FacadeDeps {
    /// `providers.get(id)`.
    pub provider: ProviderLookup,
    /// The credential store the resolution reads.
    pub credentials: Arc<dyn CredentialStore>,
    /// The ambient environment the resolution falls back to.
    pub auth_context: Arc<dyn AuthContext>,
}

impl std::fmt::Debug for FacadeDeps {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("FacadeDeps").finish_non_exhaustive()
    }
}

/// Which entry point the caller used, selecting the provider function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    /// `stream`.
    Full,
    /// `streamSimple`.
    Simple,
}

impl StreamKind {
    /// The member name used in a refusal.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Full => "stream",
            Self::Simple => "streamSimple",
        }
    }

    fn pick(self, provider: &FacadeProvider) -> Option<&StreamFn> {
        match self {
            Self::Full => provider.stream.as_ref(),
            Self::Simple => provider.stream_simple.as_ref(),
        }
    }
}

/// `ModelsImpl.stream`: the stream assembly, returned synchronously.
///
/// The stream is empty at first. The transcript is normalised before returning; the guards,
/// resolution, composition and the provider's own stream all run behind it, and any failure there
/// becomes the terminal `error` event so a draining caller sees one shape for every failure.
pub fn stream(
    model: &Model,
    context: &Context,
    options: CallerOptions,
    deps: &FacadeDeps,
) -> AssistantMessageEventStream {
    stream_with(model, context, options, deps, StreamKind::Full, None)
}

/// `ModelsImpl.streamSimple`.
pub fn stream_simple(
    model: &Model,
    context: &Context,
    options: CallerOptions,
    deps: &FacadeDeps,
) -> AssistantMessageEventStream {
    stream_with(model, context, options, deps, StreamKind::Simple, None)
}

/// The shared body: normalise now, do the rest behind the returned stream.
fn stream_with(
    model: &Model,
    context: &Context,
    options: CallerOptions,
    deps: &FacadeDeps,
    kind: StreamKind,
    observer: Option<Arc<LazyStreamObserver>>,
) -> AssistantMessageEventStream {
    // Step 1, before the stream exists.
    let transcript = normalize_context(context.clone());

    let stream_model = model.clone();
    let deps = deps.clone();

    lazy_stream(
        model,
        move || async move {
            let model = stream_model;
            let provider_id = model.provider.clone();

            // Step 2: the type assert first, then the lookup - the order decides the message.
            require_chat_model(&pi_ai_core::AnyModel::Chat(model.clone()))
                .map_err(|error| ThrownValue::Message(error.message()))?;
            let provider = (deps.provider)(provider_id.as_str()).ok_or_else(|| {
                ThrownValue::Message(DispatchError::UnknownProvider(provider_id.clone()).message())
            })?;

            // Step 3a: auth.
            let overrides = resolution_overrides(&options);
            let resolution = get_auth(
                AuthTarget::Model(&pi_ai_core::AnyModel::Chat(model.clone())),
                Some(&provider.auth),
                deps.credentials.as_ref(),
                deps.auth_context.as_ref(),
                overrides.as_ref(),
            )
            .await
            .map_err(|error: ModelsError| ThrownValue::Message(error.message))?;
            let resolution: AuthResult = resolution
                .ok_or_else(|| ThrownValue::Message(unconfigured(provider_id.as_str()).message))?;

            // Step 3b: options.
            let composed = compose_request(
                &pi_ai_core::AnyModel::Chat(model.clone()),
                &resolution,
                None,
                &options,
            )
            .map_err(|error| ThrownValue::Message(error.message))?;

            // Step 3c: the provider's own stream.
            let stream_fn = kind.pick(&provider).ok_or_else(|| {
                ThrownValue::Message(format!(
                    "Provider {} does not implement {}",
                    provider_id.as_str(),
                    kind.name()
                ))
            })?;
            let inner = stream_fn(&model, &transcript, &composed);
            Ok(LazySource {
                stream: inner,
                result: None,
            })
        },
        observer,
        None,
        now_millis,
    )
}

/// The resolution overrides the caller's options imply.
fn resolution_overrides(options: &CallerOptions) -> Option<AuthResolutionOverrides> {
    let api_key = options.api_key.clone();
    let env = options.env.clone();
    if api_key.is_none() && env.is_none() {
        return None;
    }
    Some(AuthResolutionOverrides {
        api_key,
        env,
        ..Default::default()
    })
}

/// The wall clock in milliseconds, matching `Date.now()`.
fn now_millis() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}
