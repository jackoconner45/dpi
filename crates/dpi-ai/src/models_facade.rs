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
// `observeModelRequest` is wired here too: the observer is built from the caller's telemetry sink
// (or is absent for the original's no-op context) and passed to `lazy_stream`, so the request's
// span, first-chunk event, completed-block events and result attributes see the same event sequence
// the caller does.
//
// [`generate_images`] is the same assembly for `ModelsImpl.generateImages`, which is a whole
// operation rather than a stream, so it is one `async fn` instead of a returned stream. It keeps the
// original's order too: the provider is looked up, its `generateImages` member is required, auth is
// resolved, the options are composed, and the adapter runs - and every failure on that path is an
// error *result*, never a thrown error, because `imageErrorResult` is what the original catches into.

use std::sync::Arc;

use dpi_ai_core::Model;
use dpi_ai_core::context::Context;
use dpi_ai_core::stream::AssistantMessageEventStream;
use dpi_ai_core::transcript::normalize_context;
use dpi_ai_core::{
    AssistantImages, ClassifierContext, ClassifierModel, ClassifierResult, DpiDecisionOptions,
    ImageModel, ImagesContext, ImagesStopReason, JsNumber,
};

use crate::apply_auth::{CallerOptions, ComposedRequest, compose_request, unconfigured};
use crate::auth::{
    AuthContext, AuthInteraction, AuthResolutionOverrides, AuthResult, AuthTarget, AuthType,
    Credential, CredentialStore, LoginOptions, ModelsError, ModelsErrorCode, ProviderAuth,
    SetCredential, get_auth,
};
use crate::catalog_refresh::{
    ModelsRefreshOptions, ModelsRefreshResult, RefreshDeps, RefreshableProvider,
};
use crate::dispatch::{DispatchError, require_chat_model};
use crate::images::ImagesRequest;
use crate::images::options::ImagesOptions;
use crate::lazy::ThrownValue;
use crate::lazy_stream::{LazySource, lazy_stream};
use crate::provider_catalog::Catalog;

/// A provider's stream function: one request, from a normalised transcript.
pub type StreamFn = Arc<
    dyn Fn(&Model, &dpi_ai_core::TranscriptContext, &ComposedRequest) -> AssistantMessageEventStream
        + Send
        + Sync,
>;

/// What the facade needs from a provider it has already resolved auth for.
///
/// This is the seam between the facade and whatever serves the request. `provider_registry::Provider`
/// implements it by routing on the model's api; a test double implements it by recording the call.
/// The trait exists so the facade does not have to know which of the two it holds - the join the
/// previous turns were missing.
pub trait ProviderDispatch: Send + Sync {
    /// `stream` or `streamSimple`, by kind.
    fn dispatch(
        &self,
        kind: StreamKind,
        model: &Model,
        transcript: &dpi_ai_core::TranscriptContext,
        composed: ComposedRequest,
        cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> AssistantMessageEventStream;

    /// Whether the member is declared at all, so the facade can refuse by name before dispatching.
    fn supports(&self, kind: StreamKind) -> bool;
}

/// `ProviderDispatch` backed by two optional stream functions.
///
/// Used by the facade's own tests, and by a caller that has one function per member rather than a
/// registry entry.
pub struct FunctionDispatch {
    /// `stream`.
    pub stream: Option<StreamFn>,
    /// `streamSimple`.
    pub stream_simple: Option<StreamFn>,
}

impl std::fmt::Debug for FunctionDispatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FunctionDispatch")
            .field("stream", &self.stream.is_some())
            .field("stream_simple", &self.stream_simple.is_some())
            .finish()
    }
}

impl ProviderDispatch for FunctionDispatch {
    fn dispatch(
        &self,
        kind: StreamKind,
        model: &Model,
        transcript: &dpi_ai_core::TranscriptContext,
        composed: ComposedRequest,
        _cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> AssistantMessageEventStream {
        match kind.pick(self) {
            Some(member) => member(model, transcript, &composed),
            // The facade checks `supports` first, so reaching here is a caller error rather than a
            // provider outcome.
            None => finished_stream(),
        }
    }

    fn supports(&self, kind: StreamKind) -> bool {
        kind.pick(self).is_some()
    }
}

/// A stream that is already finished and carried nothing: the "cannot happen" fallback.
fn finished_stream() -> AssistantMessageEventStream {
    let (sender, stream) =
        AssistantMessageEventStream::new(dpi_ai_core::stream::StreamTiming::frozen());
    sender.end(None);
    stream
}

/// One provider as the facade needs it.
pub struct FacadeProvider {
    /// The provider id models are keyed by.
    pub id: String,
    /// Its auth semantics. Always present in the original, even for a keyless local server.
    pub auth: ProviderAuth,
    /// The request server: a registry entry, or a pair of functions.
    pub dispatch: Arc<dyn ProviderDispatch>,
}

impl std::fmt::Debug for FacadeProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FacadeProvider")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl FacadeProvider {
    /// A provider whose members come from two functions.
    #[must_use]
    pub fn from_functions(id: &str, auth: ProviderAuth, dispatch: FunctionDispatch) -> Self {
        Self {
            id: id.to_string(),
            auth,
            dispatch: Arc::new(dispatch),
        }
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
    /// The default identity a request carries, set by [`with_client_identity`].
    pub identity: Option<dpi_ai_core::ClientIdentity>,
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

    fn pick(self, functions: &FunctionDispatch) -> Option<&StreamFn> {
        match self {
            Self::Full => functions.stream.as_ref(),
            Self::Simple => functions.stream_simple.as_ref(),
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
    stream_with(model, context, options, deps, StreamKind::Full)
}

/// `ModelsImpl.streamSimple`.
pub fn stream_simple(
    model: &Model,
    context: &Context,
    options: CallerOptions,
    deps: &FacadeDeps,
) -> AssistantMessageEventStream {
    stream_with(model, context, options, deps, StreamKind::Simple)
}

/// `ModelsImpl.complete`: `stream(...).result()`.
///
/// The original awaits the stream's result promise; here the producer runs on its own task, so this
/// drains the events and reads the recorded result. The result is always present once the stream is
/// finished; the fallback is a pending message carrying the model's identity, which is the shape a
/// stream that ended without a terminal event leaves.
pub async fn complete(
    model: &Model,
    context: &Context,
    options: CallerOptions,
    deps: &FacadeDeps,
) -> dpi_ai_core::message::AssistantMessage {
    let stream = stream(model, context, options, deps);
    finished_result(&stream, model).await
}

/// `ModelsImpl.completeSimple`.
pub async fn complete_simple(
    model: &Model,
    context: &Context,
    options: CallerOptions,
    deps: &FacadeDeps,
) -> dpi_ai_core::message::AssistantMessage {
    let stream = stream_simple(model, context, options, deps);
    finished_result(&stream, model).await
}

/// Drains a stream and reads its result.
async fn finished_result(
    stream: &AssistantMessageEventStream,
    model: &Model,
) -> dpi_ai_core::message::AssistantMessage {
    crate::stream::collect_events(stream).await;
    stream.result().unwrap_or_else(|| {
        dpi_ai_core::message::AssistantMessage::pending(
            model.api.clone(),
            model.provider.clone(),
            model.id.clone(),
            JsNumber::new(now_millis()),
        )
    })
}

/// `ModelsImpl.getAuth`: resolve a provider's or a model's auth, or `None` when the provider is not
/// registered or is not configured.
///
/// A model target merges the model's own `headers` onto the resolution, which is the original's
/// post-step for the overload that takes a model.
pub async fn get_auth_for(
    target: AuthTarget<'_>,
    deps: &FacadeDeps,
    overrides: Option<&AuthResolutionOverrides>,
) -> Result<Option<AuthResult>, ModelsError> {
    let Some(provider) = (deps.provider)(target.provider_id()) else {
        return Ok(None);
    };
    get_auth(
        target,
        Some(&provider.auth),
        deps.credentials.as_ref(),
        deps.auth_context.as_ref(),
        overrides,
    )
    .await
}

/// `ModelsImpl.login`: run the provider's flow, then store the credential under the store lock.
pub async fn login(
    provider_id: &str,
    auth_type: AuthType,
    interaction: &dyn AuthInteraction,
    options: Option<&LoginOptions>,
    deps: &FacadeDeps,
) -> Result<Credential, ModelsError> {
    let provider = (deps.provider)(provider_id).ok_or_else(|| {
        ModelsError::new(
            ModelsErrorCode::Provider,
            format!("Unknown provider: {provider_id}"),
        )
    })?;
    let credential = match auth_type {
        AuthType::ApiKey => {
            let Some(api_key) = provider.auth.api_key.as_ref() else {
                return Err(unsupported_login(provider_id, auth_type));
            };
            match api_key.login(interaction).await? {
                Some(credential) => Credential::from(credential),
                None => return Err(unsupported_login(provider_id, auth_type)),
            }
        }
        AuthType::OAuth => {
            let Some(oauth) = provider.auth.oauth.as_ref() else {
                return Err(unsupported_login(provider_id, auth_type));
            };
            Credential::from(oauth.login(interaction, options).await?)
        }
    };
    deps.credentials
        .modify(
            provider_id,
            &SetCredential {
                credential: credential.clone(),
            },
        )
        .await
        .map_err(|error| {
            ModelsError::new(
                ModelsErrorCode::Auth,
                format!(
                    "Credential store modify failed for {provider_id}: {}",
                    error.message
                ),
            )
        })?;
    Ok(credential)
}

fn unsupported_login(provider_id: &str, auth_type: AuthType) -> ModelsError {
    ModelsError::new(
        ModelsErrorCode::Auth,
        format!(
            "{provider_id} does not support {} login",
            auth_type.as_str()
        ),
    )
}

/// `ModelsImpl.logout`: delete the provider's stored credential.
pub async fn logout(provider_id: &str, deps: &FacadeDeps) -> Result<(), ModelsError> {
    deps.credentials.delete(provider_id).await.map_err(|error| {
        ModelsError::new(
            ModelsErrorCode::Auth,
            format!(
                "Credential store delete failed for {provider_id}: {}",
                error.message
            ),
        )
    })
}

/// `ModelsImpl.refresh`: the dynamic-catalog refresh over the providers the caller holds.
pub async fn refresh(
    providers: &[Arc<dyn RefreshableProvider>],
    deps: &RefreshDeps,
    options: &ModelsRefreshOptions,
) -> ModelsRefreshResult {
    crate::catalog_refresh::refresh(providers, deps, options).await
}

/// `ModelsImpl.getAvailable`: the configured providers' chat models, after each filter.
pub async fn get_available(
    catalog: &Catalog,
    deps: &FacadeDeps,
    provider_id: Option<&str>,
) -> Vec<Model> {
    let states = credential_states(catalog, deps, provider_id).await;
    catalog
        .available(provider_id, &|id, _auth| states.get(id).cloned().flatten())
        .into_iter()
        .filter_map(|model| match model {
            dpi_ai_core::AnyModel::Chat(chat) => Some(chat),
            _ => None,
        })
        .collect()
}

/// `ModelsImpl.getAllAvailable`: every configured provider's models of every type.
pub async fn get_all_available(
    catalog: &Catalog,
    deps: &FacadeDeps,
    provider_id: Option<&str>,
) -> Vec<dpi_ai_core::AnyModel> {
    let states = credential_states(catalog, deps, provider_id).await;
    catalog.all_available(provider_id, &|id, _auth| states.get(id).cloned().flatten())
}

/// `ModelsImpl.getAvailableOfType`: the all-types list narrowed to one model type.
pub async fn get_available_of_type(
    model_type: dpi_ai_core::ModelType,
    catalog: &Catalog,
    deps: &FacadeDeps,
    provider_id: Option<&str>,
) -> Vec<dpi_ai_core::AnyModel> {
    get_all_available(catalog, deps, provider_id)
        .await
        .into_iter()
        .filter(|model| model.model_type() == model_type)
        .collect()
}

/// Whether each provider is configured and which credential it holds, as the filters need both.
async fn credential_states(
    catalog: &Catalog,
    deps: &FacadeDeps,
    provider_id: Option<&str>,
) -> std::collections::HashMap<String, Option<Option<Credential>>> {
    let mut states = std::collections::HashMap::new();
    for provider in catalog.providers() {
        if provider_id.is_some_and(|id| id != provider.id) {
            continue;
        }
        let configured = get_auth(
            AuthTarget::Provider(&provider.id),
            Some(&provider.auth),
            deps.credentials.as_ref(),
            deps.auth_context.as_ref(),
            None,
        )
        .await
        .ok()
        .flatten()
        .is_some();
        let state = if configured {
            Some(deps.credentials.read(&provider.id).await.ok().flatten())
        } else {
            None
        };
        states.insert(provider.id.clone(), state);
    }
    states
}

/// `withClientIdentity`: the same deps with a default identity, which a request's own identity
/// overrides field by field.
#[must_use]
pub fn with_client_identity(
    deps: &FacadeDeps,
    identity: dpi_ai_core::ClientIdentity,
) -> FacadeDeps {
    let mut decorated = deps.clone();
    decorated.identity = Some(identity);
    decorated
}

/// `hasApi`: a chat model whose api is exactly `api`. A non-chat model never matches.
#[must_use]
pub fn has_api(model: &dpi_ai_core::AnyModel, api: &str) -> bool {
    matches!(model, dpi_ai_core::AnyModel::Chat(chat) if chat.api.as_str() == api)
}

/// `ModelsImpl.streamDeferred`: no built-in api serves a deferred response, so this is the same
/// terminal error the original's member-absent refusal produces.
pub fn stream_deferred(
    model: &Model,
    _handle: &dpi_ai_core::message::DeferredHandle,
    options: CallerOptions,
    _deps: &FacadeDeps,
) -> AssistantMessageEventStream {
    let message = deferred_unsupported(model.provider.as_str());
    // `observeModelRequest(model, options, true)`: a deferred fetch is the `dpi.ai.poll` span.
    let observer = crate::telemetry::observe_model_request(
        model,
        requested_reasoning(&options).as_deref(),
        true,
        options.telemetry.clone(),
    );
    lazy_stream(
        model,
        move || async move { Err(ThrownValue::Message(message)) },
        observer,
        None,
        now_millis,
    )
}

/// `ModelsImpl.fetchDeferred`.
pub async fn fetch_deferred(
    model: &Model,
    handle: &dpi_ai_core::message::DeferredHandle,
    options: CallerOptions,
    deps: &FacadeDeps,
) -> dpi_ai_core::message::AssistantMessage {
    let stream = stream_deferred(model, handle, options, deps);
    finished_result(&stream, model).await
}

/// `ModelsImpl.cancelDeferred`: the same refusal, as an error rather than a stream.
pub async fn cancel_deferred(
    model: &Model,
    _handle: &dpi_ai_core::message::DeferredHandle,
    _options: CallerOptions,
    _deps: &FacadeDeps,
) -> Result<(), ModelsError> {
    Err(ModelsError::new(
        ModelsErrorCode::Provider,
        deferred_unsupported(model.provider.as_str()),
    ))
}

fn deferred_unsupported(provider_id: &str) -> String {
    format!("Provider {provider_id} does not support deferred responses")
}

/// The shared body: normalise now, do the rest behind the returned stream.
fn stream_with(
    model: &Model,
    context: &Context,
    options: CallerOptions,
    deps: &FacadeDeps,
    kind: StreamKind,
) -> AssistantMessageEventStream {
    // Step 1, before the stream exists.
    let transcript = normalize_context(context.clone());
    // `observeModelRequest(model, options, false)`: absent when the caller supplied no sink.
    let observer = crate::telemetry::observe_model_request(
        model,
        requested_reasoning(&options).as_deref(),
        false,
        options.telemetry.clone(),
    );

    let stream_model = model.clone();
    let deps = deps.clone();

    lazy_stream(
        model,
        move || async move {
            let model = stream_model;
            let provider_id = model.provider.clone();

            // Step 2: the type assert first, then the lookup - the order decides the message.
            require_chat_model(&dpi_ai_core::AnyModel::Chat(model.clone()))
                .map_err(|error| ThrownValue::Message(error.message()))?;
            let provider = (deps.provider)(provider_id.as_str()).ok_or_else(|| {
                ThrownValue::Message(DispatchError::UnknownProvider(provider_id.clone()).message())
            })?;

            // Step 3a: auth.
            let overrides = resolution_overrides(&options);
            let resolution = get_auth(
                AuthTarget::Model(&dpi_ai_core::AnyModel::Chat(model.clone())),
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
                &dpi_ai_core::AnyModel::Chat(model.clone()),
                &resolution,
                deps.identity.as_ref(),
                &options,
            )
            .map_err(|error| ThrownValue::Message(error.message))?;

            // Step 3c: the provider's own stream, through whatever serves it.
            if !provider.dispatch.supports(kind) {
                return Err(ThrownValue::Message(format!(
                    "Provider {} does not implement {}",
                    provider_id.as_str(),
                    kind.name()
                )));
            }
            let inner = provider
                .dispatch
                .dispatch(kind, &model, &transcript, composed, None);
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

/// The scalar reasoning level a caller asked for, as `options.reasoning` on the original's request.
fn requested_reasoning(options: &CallerOptions) -> Option<String> {
    options
        .provider_options
        .as_ref()
        .and_then(|options| options.get("reasoning"))
        .and_then(dpi_ai_core::json::JsonValue::as_str)
        .map(str::to_string)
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

/// What the facade needs from a provider that generates images: `provider.generateImages`.
///
/// The original's provider owns a map of api id to image implementation and reports the ones it does
/// not have; [`crate::images::RegistryImages`] is that map for this package's providers, and a test
/// double implements this trait to record the call.
#[async_trait::async_trait]
pub trait ImagesDispatch: Send + Sync {
    /// Generate images for one prompt, with the already-composed options.
    async fn generate_images(
        &self,
        model: &ImageModel,
        context: &ImagesContext,
        options: ImagesOptions,
        request: &ImagesRequest,
    ) -> AssistantImages;
}

/// `ModelsImpl.generateImages`: the auth-resolving image entry point.
///
/// `images` is the provider's own `generateImages` member; `None` is a provider that does not generate
/// images, which the original reports as `Provider <id> does not support image generation`. Every
/// failure becomes an [`AssistantImages`] with `stopReason` `error` (or `aborted` when the caller
/// cancelled), which is `imageErrorResult`.
///
/// The original's `assertImageModel` has no counterpart: this takes an `&ImageModel`, so the check is
/// the type. `applyAuth`'s composition is shared with `stream`, so a proxy base URL, a caller key and
/// header overrides reach an image request by the same rules.
pub async fn generate_images(
    model: &ImageModel,
    context: &ImagesContext,
    options: &CallerOptions,
    deps: &FacadeDeps,
    images: Option<&dyn ImagesDispatch>,
    request: &ImagesRequest,
) -> AssistantImages {
    let aborted = || {
        request
            .hooks
            .cancel
            .as_ref()
            .is_some_and(dpi_ai_core::CancelToken::is_cancelled)
    };
    match generate_images_inner(model, context, options, deps, images, request).await {
        Ok(result) => result,
        Err(message) => image_error_result(model, &message, aborted(), request.timestamp),
    }
}

async fn generate_images_inner(
    model: &ImageModel,
    context: &ImagesContext,
    options: &CallerOptions,
    deps: &FacadeDeps,
    images: Option<&dyn ImagesDispatch>,
    request: &ImagesRequest,
) -> Result<AssistantImages, String> {
    let provider_id = model.provider.clone();
    let provider = (deps.provider)(provider_id.as_str())
        .ok_or_else(|| DispatchError::UnknownProvider(provider_id.clone()).message())?;
    let Some(images) = images else {
        return Err(format!(
            "Provider {} does not support image generation",
            provider_id.as_str()
        ));
    };
    let resolution = get_auth(
        AuthTarget::Model(&dpi_ai_core::AnyModel::Image(model.clone())),
        Some(&provider.auth),
        deps.credentials.as_ref(),
        deps.auth_context.as_ref(),
        resolution_overrides(options).as_ref(),
    )
    .await
    .map_err(|error: ModelsError| error.message)?;
    let resolution: AuthResult =
        resolution.ok_or_else(|| unconfigured(provider_id.as_str()).message)?;
    let composed = compose_request(
        &dpi_ai_core::AnyModel::Image(model.clone()),
        &resolution,
        None,
        options,
    )
    .map_err(|error| error.message)?;
    // `{...requestOptions}`: the caller's own image options under the four composed members, which is
    // why the adapter can read `aspectRatio`/`size` out of the same object it reads the key from.
    let composed_options = composed
        .provider_options
        .as_ref()
        .and_then(|object| {
            serde_json::from_str::<ImagesOptions>(
                &dpi_ai_core::json::JsonValue::Object(object.clone()).to_json_text(),
            )
            .ok()
        })
        .unwrap_or_default();
    // The composition can only have moved the base URL here, so the model stays an image model.
    let request_model = match composed.model {
        dpi_ai_core::AnyModel::Image(image) => image,
        _ => model.clone(),
    };
    Ok(images
        .generate_images(&request_model, context, composed_options, request)
        .await)
}

/// What the facade needs from a provider that classifies: `provider.classify`.
///
/// The original's provider owns a map of classifier api id to implementation and reports the ones
/// it does not have as `Provider <id> has no classifier implementation for "<api>"`; a provider
/// with no `classify` at all is reported as `Provider <id> does not support classification`.
/// [`crate::provider_registry::Provider`] implements this trait by routing on the model's api.
#[async_trait::async_trait]
pub trait ClassifyDispatch: Send + Sync {
    /// Classify structured state, with the already-composed options.
    async fn classify(
        &self,
        model: &ClassifierModel,
        context: &ClassifierContext,
        options: Option<DpiDecisionOptions>,
    ) -> ClassifierResult;
}

/// `ModelsImpl.classify`: the auth-resolving classifier entry point.
///
/// `classify` is the provider's own `classify` member; `None` is a provider that does not
/// classify, which the original reports as `Provider <id> does not support classification`. Every
/// failure becomes a [`ClassifierResult`] with `stopReason` `error` (or `aborted` when the caller
/// cancelled), which is `classifierErrorResult`.
///
/// The original's `assertClassifierModel`/`assertClassifierInputSupported` run before the provider
/// lookup, so a non-classifier model reports the type even for an unknown provider.
pub async fn classify(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: &CallerOptions,
    deps: &FacadeDeps,
    classify: Option<&dyn ClassifyDispatch>,
) -> ClassifierResult {
    // Cancellation is observed by the member's own hooks, not here: `CallerOptions` carries no
    // signal, so a facade-level refusal is never `aborted`.
    match classify_inner(model, context, options, deps, classify).await {
        Ok(result) => result,
        Err(message) => crate::dispatch::classifier_error_result(model, &message, false),
    }
}

async fn classify_inner(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: &CallerOptions,
    deps: &FacadeDeps,
    classify: Option<&dyn ClassifyDispatch>,
) -> Result<ClassifierResult, String> {
    crate::dispatch::require_classifier_model(&dpi_ai_core::AnyModel::Classifier(model.clone()))
        .map_err(|error| error.message())?;
    crate::dispatch::require_classifier_input_supported(model, context)
        .map_err(|error| error.message())?;
    let provider_id = model.provider.clone();
    let provider = (deps.provider)(provider_id.as_str())
        .ok_or_else(|| DispatchError::UnknownProvider(provider_id.clone()).message())?;
    let Some(classify) = classify else {
        return Err(crate::provider_registry::no_classification_support_message(
            provider_id.as_str(),
        ));
    };
    let resolution = get_auth(
        AuthTarget::Model(&dpi_ai_core::AnyModel::Classifier(model.clone())),
        Some(&provider.auth),
        deps.credentials.as_ref(),
        deps.auth_context.as_ref(),
        resolution_overrides(options).as_ref(),
    )
    .await
    .map_err(|error: ModelsError| error.message)?;
    let resolution: AuthResult =
        resolution.ok_or_else(|| unconfigured(provider_id.as_str()).message)?;
    let composed = compose_request(
        &dpi_ai_core::AnyModel::Classifier(model.clone()),
        &resolution,
        None,
        options,
    )
    .map_err(|error| error.message)?;
    // `{...requestOptions}`: the caller's own classifier options under the four composed members,
    // which is why the adapter reads `temperature`/`sessionId` out of the same object it reads the
    // key from.
    let composed_options = composed.provider_options.as_ref().and_then(|object| {
        serde_json::from_str::<DpiDecisionOptions>(
            &dpi_ai_core::json::JsonValue::Object(object.clone()).to_json_text(),
        )
        .ok()
    });
    // The composition can only have moved the base URL here, so the model stays a classifier model.
    let request_model = match composed.model {
        dpi_ai_core::AnyModel::Classifier(classifier) => classifier,
        _ => model.clone(),
    };
    Ok(classify
        .classify(&request_model, context, composed_options)
        .await)
}

/// `imageErrorResult`: the result a failed image request reports.
#[must_use]
pub fn image_error_result(
    model: &ImageModel,
    message: &str,
    aborted: bool,
    timestamp: f64,
) -> AssistantImages {
    AssistantImages {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        output: Vec::new(),
        response_id: None,
        usage: None,
        stop_reason: if aborted {
            ImagesStopReason::Aborted
        } else {
            ImagesStopReason::Error
        },
        error_message: Some(message.to_string()),
        timestamp: JsNumber::new(timestamp),
        extra: dpi_ai_core::Extra::new(),
    }
}

/// The wall clock in milliseconds, matching `Date.now()`.
fn now_millis() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}
