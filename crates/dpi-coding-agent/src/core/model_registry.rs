// The synchronous compatibility facade extensions see: `core/model-registry.ts`.
//
// The coding agent's internals talk to `ModelRuntime` directly. An extension cannot: it is handed a
// registry, and the registry is the runtime's own answers plus two policies that only exist for an
// extension's benefit.
//
//   * **`getApiKeyAndHeaders` never fails.** An extension asking for a model's auth gets
//     `{ ok: true }` or `{ ok: false, error }`, never a rejected promise, because an extension has no
//     place to put a rejection: it would become an unhandled promise. The unconfigured case is where
//     the policy lives - a provider with no auth resolves nothing, and the compatibility headers are
//     then what a `models.json` or an extension declared; an `authHeader` registration with no key is
//     the one refusal, as `No API key found for "provider"` rather than the resolver's own sentence.
//   * **`getApiKeyForProvider` swallows a failure** and answers `undefined`. The same reasoning: a
//     status check must not throw.
//
// Everything else is one delegation, and the delegations are listed here rather than in the runtime
// so that `ModelRuntime` stays the thing a session uses and this stays the shape an extension was
// written against.
//
// ## Deviations
//
//   * **Model types are one `AnyModel`, not a type map.** The original's `getModelsOfType<TType>` and
//     `findOfType<TType>` select their return type with a TypeScript type parameter. Rust has no such
//     selection over a runtime string, so both take a [`ModelType`] and answer [`AnyModel`] - the
//     union that already carries its `model_type`. A caller that wants a chat model matches on it,
//     which is one `match` the original's type system saved it.
//   * **`stream`/`streamSimple`/`complete` go through the session transport when one is bound, and
//     through dpi-ai's own facade otherwise.** The original delegates to its `Models` runtime;
//     [`ModelRegistry::with_transport`] carries the session's `provider_stream` closure the hosts
//     build, which is that delegation for a session. A registry constructed bare (`new`/`with_cache`)
//     runs the same assembly itself - `dpi_ai::models_facade` over this runtime's providers and
//     credentials - so an extension's call works with or without a host. The only refusal left is a
//     missing Tokio runtime context, which no facade call can be driven without.
//   * **`classify` and `generateImages` are dpi-ai's facade calls.** `classify` prefers the model's
//     provider map when that provider implements classifiers, and otherwise the package-wide
//     classifier registry ([`dpi_ai::classifiers::RegistryClassifiers`]); `generateImages` uses
//     [`dpi_ai::images::RegistryImages`]. Both are the same auth-composing assemblies a chat turn goes
//     through, so a proxy, a caller key and a base URL reach them by the same rules.

use std::future::Future;
use std::sync::{Arc, OnceLock};

use dpi_ai::apply_auth::CallerOptions;
use dpi_ai::auth::AuthResult;
use dpi_ai::auth::ModelsError;
use dpi_ai::models_facade::{FacadeDeps, FacadeProvider};
use dpi_ai_core::stream::{AssistantMessageEventStream, StreamTiming};
use dpi_ai_core::{
    AnyModel, AssistantMessage, JsonValue, Model, ModelType, ProviderHeaders, StopReason,
};

use crate::core::model_runtime::VirtualModelRegistration;
use crate::core::model_runtime::{AuthStatus, ModelRuntime};
use crate::core::provider_composer::{
    AUTH_HEADER_WITHOUT_KEY, CompatibilityRequestConfig, configured_request_auth_status,
    resolve_compatibility_request_config,
};
use crate::resolve_config_value::ConfigValueCache;

/// The message `stream`/`streamSimple`/`complete` report when the facade cannot be driven at all:
/// no session transport is bound and the call is not inside a Tokio runtime.
///
/// The methods run dpi-ai's own stream assembly over this registry's runtime, which spawns its setup
/// on the ambient runtime; a caller with neither a bound transport nor a runtime has no task to run
/// it on. That is a precondition, not a missing port, and it is the only refusal left.
pub const STREAM_UNAVAILABLE: &str = "ModelRegistry.stream needs a Tokio runtime context or a bound session transport (with_transport)";

/// `ResolvedRequestAuth`: what a request would carry, as a value rather than a rejection.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedRequestAuth {
    /// The key, when the provider takes one.
    pub api_key: Option<String>,
    /// Extra headers, including a configured `Authorization`.
    pub headers: Option<ProviderHeaders>,
    /// A base URL that overrides the model's.
    pub base_url: Option<String>,
    /// Provider-scoped environment variables.
    pub env: Option<dpi_ai_core::ProviderEnv>,
}

/// `ResolvedRequestAuth` with its failure case, `{ ok: true, ... } | { ok: false, error }`.
#[derive(Clone, Debug, PartialEq)]
pub enum RequestAuth {
    /// The request can be made.
    Ok(ResolvedRequestAuth),
    /// It cannot, and this is what an extension shows.
    Failed(String),
}

/// `ModelsRefreshResult`: what a refresh did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RefreshOutcome {
    /// Whether the caller cancelled it.
    pub aborted: bool,
    /// Per-provider failures, in provider order.
    pub errors: Vec<(String, String)>,
}

/// The facade over one runtime.
///
/// Holds an `Arc` because an extension keeps it and the session keeps the runtime; both must see one
/// table.
pub struct ModelRegistry {
    runtime: Arc<ModelRuntime>,
    /// The config-value cache the compatibility headers resolve through, shared with the runtime's
    /// composer when it has one.
    cache: Arc<ConfigValueCache>,
    /// The session's transport and the runtime handle `complete` blocks on, when a host bound
    /// them. The original's `ModelRegistry` delegates `stream`/`complete` to its `Models`
    /// runtime; here the transport is the equivalent - the `provider_stream` closure the host
    /// builds over the same runtime, credentials and proxy - so an extension's own model call
    /// takes the session's configuration rather than a second one. `None` (the default) sends
    /// the call through dpi-ai's facade over this runtime's own providers and credentials.
    transport: Option<(Arc<dyn dpi_agent::StreamFn>, tokio::runtime::Handle)>,
}

impl std::fmt::Debug for ModelRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModelRegistry")
            .field("providers", &self.runtime.provider_ids())
            .field("error", &self.runtime.get_error())
            .finish_non_exhaustive()
    }
}

/// The transport's options from the registry call's loosely-typed `options`, defaulting the way
/// `SessionModels::complete` does: absent or null means the defaults, anything else must
/// deserialize as stream options.
fn stream_options_from(
    options: Option<&JsonValue>,
) -> Result<dpi_ai_core::SimpleStreamOptions, String> {
    match options {
        None => Ok(dpi_ai_core::SimpleStreamOptions::default()),
        Some(value) if value.is_null() => Ok(dpi_ai_core::SimpleStreamOptions::default()),
        Some(value) => serde_json::from_value(value.clone().into())
            .map_err(|error| format!("options are not stream options: {error}")),
    }
}

/// The runtime's credentials behind the facade's `Arc<dyn CredentialStore>`.
///
/// `RuntimeCredentials` is the session's store (stored credentials plus the process's runtime keys),
/// and a turn's facade reads through it; `ModelRegistry` holds a `ModelRuntime`, not a store, so this
/// is the two-line bridge that keeps the runtime key overrides visible to an extension's call instead
/// of a second store that would not see them.
struct RuntimeCredentialStore(Arc<ModelRuntime>);

#[async_trait::async_trait]
impl dpi_ai::auth::CredentialStore for RuntimeCredentialStore {
    async fn read(
        &self,
        provider_id: &str,
    ) -> Result<Option<dpi_ai::auth::Credential>, ModelsError> {
        self.0.credentials().read(provider_id).await
    }

    async fn list(&self) -> Result<Vec<dpi_ai::auth::CredentialInfo>, ModelsError> {
        self.0.credentials().list().await
    }

    async fn modify(
        &self,
        provider_id: &str,
        mutation: &dyn dpi_ai::auth::CredentialMutation,
    ) -> Result<Option<dpi_ai::auth::Credential>, ModelsError> {
        self.0.credentials().modify(provider_id, mutation).await
    }

    async fn delete(&self, provider_id: &str) -> Result<(), ModelsError> {
        self.0.credentials().delete(provider_id).await
    }
}

/// The caller options the facade composes from a registry call's loosely-typed options.
///
/// The original spreads its whole option object and then overrides the four auth members, so every
/// other member reaches the provider untouched: the four are set here and the rest is
/// `provider_options`, exactly as `session_builder::provider_stream` passes them.
fn caller_options(options: &dpi_ai_core::SimpleStreamOptions) -> CallerOptions {
    let provider_options =
        serde_json::to_string(options)
            .ok()
            .and_then(|text| match JsonValue::parse(&text) {
                Ok(JsonValue::Object(object)) => Some(object),
                _ => None,
            });
    CallerOptions {
        api_key: options.api_key.clone(),
        env: options.env.clone(),
        headers: options.headers.clone(),
        identity: options.identity.clone(),
        session_id: options.session_id.clone(),
        provider_options,
        ..CallerOptions::default()
    }
}

/// The caller options for a `classify`/`generateImages` call's loosely-typed `options`.
///
/// The original spreads the caller's whole option object and overrides four members from the
/// composition; the facade does the same from `provider_options`, so the object itself is kept and
/// the typed members are lifted where it has them.
fn caller_options_from_options(options: Option<&JsonValue>) -> CallerOptions {
    let object = match options {
        Some(JsonValue::Object(object)) => object,
        _ => return CallerOptions::default(),
    };
    let typed: Option<dpi_ai_core::SimpleStreamOptions> =
        serde_json::from_value(JsonValue::Object(object.clone()).into()).ok();
    let mut caller = typed.as_ref().map(caller_options).unwrap_or_default();
    caller.provider_options = Some(object.clone());
    caller
}

/// The image adapters' HTTP client: the reference client, one per process.
///
/// Image generation is the one facade call whose transport is not in the registry (its adapters take
/// a request rather than being bound to one at registration), so this is where the client comes from.
/// `dpi-ai`'s default features include its reference client; a build without them would report a
/// transport failure from the adapter rather than reach a network, which is why nothing here
/// branches on it.
fn images_http_client() -> Arc<dyn dpi_ai::http::HttpClient> {
    static CLIENT: OnceLock<Arc<dyn dpi_ai::http::HttpClient>> = OnceLock::new();
    Arc::clone(CLIENT.get_or_init(|| Arc::new(dpi_ai::http::ReqwestClient::new())))
}

/// Replays a transport's stream into a stream this registry answered with.
///
/// Return-now, set-up-behind: the source fills on its own task, this copies its events as they land
/// and ends with the source's result when no terminal event carried a message - the same replay
/// `forward_stream` performs.
async fn forward_into(
    sender: dpi_ai_core::stream::StreamSender,
    source: AssistantMessageEventStream,
) {
    loop {
        if let Some(event) = source.next() {
            sender.push(event);
            continue;
        }
        if source.is_finished() {
            break;
        }
        tokio::task::yield_now().await;
    }
    sender.end(source.result());
}

/// The wall clock in milliseconds, matching `Date.now()`.
fn now_millis() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}

impl ModelRegistry {
    /// A facade over `runtime`.
    #[must_use]
    pub fn new(runtime: Arc<ModelRuntime>) -> Self {
        Self {
            runtime,
            cache: Arc::new(ConfigValueCache::new()),
            transport: None,
        }
    }

    /// A facade sharing a config-value cache, so a `!command` header resolves once.
    #[must_use]
    pub fn with_cache(runtime: Arc<ModelRuntime>, cache: Arc<ConfigValueCache>) -> Self {
        Self {
            runtime,
            cache,
            transport: None,
        }
    }

    /// A facade that sends `stream`/`streamSimple`/`complete` through the session's own
    /// transport, like the original's delegation to its `Models` runtime. The hosts build
    /// this transport over the same runtime, credentials and proxy a turn uses. `complete`
    /// blocks on the extension's thread via `handle`, the way `SessionModels` does.
    #[must_use]
    pub fn with_transport(
        mut self,
        transport: Arc<dyn dpi_agent::StreamFn>,
        handle: tokio::runtime::Handle,
    ) -> Self {
        self.transport = Some((transport, handle));
        self
    }

    /// The runtime behind the facade, for a caller that needs the session-facing surface.
    #[must_use]
    pub fn runtime(&self) -> &Arc<ModelRuntime> {
        &self.runtime
    }

    /// `dpi-ai`'s facade dependencies over this registry's runtime.
    ///
    /// The same three a host's `provider_stream` builds: the provider table, the runtime's
    /// credentials and the process environment. Every facade call on this registry composes auth
    /// through them, so an extension's request resolves a proxy base URL, a caller key and a
    /// `!command` header by a turn's rules rather than a second set.
    fn facade_deps(&self) -> FacadeDeps {
        let runtime = Arc::clone(&self.runtime);
        FacadeDeps {
            provider: Arc::new(move |id: &str| {
                runtime.get_provider(id).map(|provider| {
                    Arc::new(FacadeProvider {
                        id: provider.id.clone(),
                        auth: provider.auth.clone(),
                        dispatch: Arc::clone(&provider)
                            as Arc<dyn dpi_ai::models_facade::ProviderDispatch>,
                    })
                })
            }),
            credentials: Arc::new(RuntimeCredentialStore(Arc::clone(&self.runtime))),
            auth_context: Arc::new(dpi_ai::auth::ProcessAuthContext),
            identity: None,
        }
    }

    /// The handle a facade call blocks on: the session's when a transport bound one, otherwise the
    /// ambient runtime's.
    fn runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        self.transport
            .as_ref()
            .map(|(_, handle)| handle.clone())
            .or_else(|| tokio::runtime::Handle::try_current().ok())
    }

    /// Drives a facade future to completion on the caller's thread.
    ///
    /// A synchronous host call cannot await, and the original's `complete`/`classify`/`generateImages`
    /// are awaited by the caller's own promise: blocking this thread is what waiting for one's own
    /// request means, and it stalls only the extension that asked.
    fn block_on<F: Future>(&self, future: F) -> Result<F::Output, String> {
        let handle = self
            .runtime_handle()
            .ok_or_else(|| STREAM_UNAVAILABLE.to_owned())?;
        Ok(handle.block_on(future))
    }

    /// `refresh`: reload `models.json`, recompose, re-derive availability.
    ///
    /// The original awaits the runtime's refresh and returns its result; the abort flag is the
    /// caller's cancelled signal, which this runtime's refresh reports as `aborted: false` because it
    /// stops between providers rather than mid-provider.
    pub async fn refresh(
        &self,
        providers: Option<&[String]>,
        force: bool,
        signal: Option<&dpi_ai_core::CancelToken>,
    ) -> RefreshOutcome {
        if signal.is_some_and(dpi_ai_core::CancelToken::is_cancelled) {
            return RefreshOutcome {
                aborted: true,
                errors: Vec::new(),
            };
        }
        let result = self.runtime.refresh(providers, Some(force)).await;
        RefreshOutcome {
            aborted: result.aborted,
            errors: result.errors.into_iter().collect(),
        }
    }

    /// `getError`: the configuration errors a user is shown, or `None`.
    #[must_use]
    pub fn get_error(&self) -> Option<String> {
        self.runtime.get_error()
    }

    /// `getAll`: every chat model the runtime lists.
    #[must_use]
    pub fn get_all(&self) -> Vec<Model> {
        self.runtime.get_models(None)
    }

    /// `getAvailable`: the usable models from the last availability pass.
    #[must_use]
    pub fn get_available(&self) -> Vec<Model> {
        self.runtime.get_available_snapshot()
    }

    /// `find`: one chat model by provider and id.
    #[must_use]
    pub fn find(&self, provider: &str, model_id: &str) -> Option<Model> {
        self.runtime.get_model(provider, model_id)
    }

    /// `findOfType`: one model of any type.
    #[must_use]
    pub fn find_of_type(
        &self,
        model_type: ModelType,
        provider: &str,
        model_id: &str,
    ) -> Option<AnyModel> {
        self.runtime
            .get_model_of_type(model_type, provider, model_id)
    }

    /// `hasConfiguredAuth`: whether the last availability pass marked the provider configured.
    #[must_use]
    pub fn has_configured_auth(&self, model: &Model) -> bool {
        self.runtime.has_configured_auth(model.provider.as_str())
    }

    /// `getApiKeyAndHeaders`: the request auth, never a rejection.
    ///
    /// The two policies are stated in the module note. The third rule here is the original's
    /// `authHeader requires a resolved API key` rewrite: the resolver's own message is replaced by the
    /// one an extension can act on, because the registrar meant "this provider needs a key" rather
    /// than "the wrapper refused".
    pub async fn get_api_key_and_headers(&self, model: &Model) -> RequestAuth {
        let target = dpi_ai::auth::AuthTarget::Model(&AnyModel::Chat(model.clone()));
        match self
            .runtime
            .get_auth(target, dpi_ai::auth::AuthResolutionOverrides::default())
            .await
        {
            Ok(Some(resolution)) => RequestAuth::Ok(ResolvedRequestAuth {
                api_key: resolution.auth.api_key.clone(),
                headers: resolution.auth.headers.clone(),
                base_url: resolution.auth.base_url.clone(),
                env: resolution.env.clone(),
            }),
            Ok(None) => match self.compatibility_request_config(model) {
                Ok(compatibility) if compatibility.auth_header => RequestAuth::Failed(format!(
                    "No API key found for \"{}\"",
                    model.provider.as_str()
                )),
                Ok(compatibility) => RequestAuth::Ok(ResolvedRequestAuth {
                    headers: compatibility.headers,
                    ..ResolvedRequestAuth::default()
                }),
                Err(message) => RequestAuth::Failed(message),
            },
            Err(error) => {
                let message = if error.message == AUTH_HEADER_WITHOUT_KEY {
                    format!("No API key found for \"{}\"", model.provider.as_str())
                } else {
                    error.message.clone()
                };
                RequestAuth::Failed(message)
            }
        }
    }

    /// `getCompatibilityRequestConfig`, over the runtime's own configuration documents.
    ///
    /// The runtime keeps both documents (the `models.json` provider entry and the extension
    /// registration), so the facade reads them from it rather than holding its own copy.
    fn compatibility_request_config(
        &self,
        model: &Model,
    ) -> Result<CompatibilityRequestConfig, String> {
        let provider_id = model.provider.as_str();
        resolve_compatibility_request_config(
            &self.cache,
            &AnyModel::Chat(model.clone()),
            self.runtime.config_provider(provider_id).as_ref(),
            self.runtime
                .get_registered_provider_config(provider_id)
                .as_ref(),
        )
    }

    /// `getProviderAuthStatus`: whether a provider is configured, and where from.
    #[must_use]
    pub fn get_provider_auth_status(&self, provider: &str) -> AuthStatus {
        self.runtime.get_provider_auth_status(provider)
    }

    /// `getProvider`: the provider the runtime lists.
    #[must_use]
    pub fn get_provider(&self, provider: &str) -> Option<Arc<dpi_ai::provider_registry::Provider>> {
        self.runtime.get_provider(provider)
    }

    /// `stream`: dpi-ai's stream assembly over this registry's runtime, or through the session's
    /// transport when a host bound one.
    ///
    /// The original delegates to its `Models` runtime. A session's equivalent is the
    /// `provider_stream` closure the hosts build against the same runtime, credentials and proxy, so
    /// that is preferred when it exists; a registry built bare runs the same assembly itself
    /// ([`dpi_ai::models_facade::stream`]), which is what makes an extension's call work without a
    /// host.
    ///
    /// # Errors
    ///
    /// Returns [`STREAM_UNAVAILABLE`] when the call has neither a bound transport nor a Tokio runtime
    /// context to run the facade's setup task on, or when `options` is not a stream-options object.
    pub fn stream(
        &self,
        model: &Model,
        context: &dpi_ai_core::context::Context,
        options: Option<&JsonValue>,
    ) -> Result<AssistantMessageEventStream, String> {
        self.open_stream(
            dpi_ai::models_facade::StreamKind::Full,
            model,
            context,
            options,
        )
    }

    /// `streamSimple`: the same route, dispatching the provider's simple member.
    ///
    /// # Errors
    ///
    /// As [`Self::stream`].
    pub fn stream_simple(
        &self,
        model: &Model,
        context: &dpi_ai_core::context::Context,
        options: Option<&JsonValue>,
    ) -> Result<AssistantMessageEventStream, String> {
        self.open_stream(
            dpi_ai::models_facade::StreamKind::Simple,
            model,
            context,
            options,
        )
    }

    /// The shared body of `stream`/`streamSimple`.
    fn open_stream(
        &self,
        kind: dpi_ai::models_facade::StreamKind,
        model: &Model,
        context: &dpi_ai_core::context::Context,
        options: Option<&JsonValue>,
    ) -> Result<AssistantMessageEventStream, String> {
        let options = stream_options_from(options)?;
        let raw_context = context.clone();
        let context = dpi_ai_core::context::TranscriptContext::normalize(context.clone());
        if let Some((transport, handle)) = self.transport.clone() {
            let model = model.clone();
            // A session transport carries one member - the simple one the agent loop streams - so
            // both entry points go through it, as they did before the facade fallback existed.
            let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
            // The spawn happens on the session's runtime, entered explicitly: an extension's host
            // call runs on a worker thread that need not have a runtime context of its own, and
            // `lazy_stream` spawns for the same reason.
            let _entered = handle.enter();
            tokio::spawn(async move {
                let source = transport.stream(&model, context, options).await;
                forward_into(sender, source).await;
            });
            return Ok(stream);
        }
        // The facade normalises the transcript itself, so it takes the caller's context.
        tokio::runtime::Handle::try_current().map_err(|_| STREAM_UNAVAILABLE.to_owned())?;
        let caller = caller_options(&options);
        Ok(match kind {
            dpi_ai::models_facade::StreamKind::Full => {
                dpi_ai::models_facade::stream(model, &raw_context, caller, &self.facade_deps())
            }
            dpi_ai::models_facade::StreamKind::Simple => dpi_ai::models_facade::stream_simple(
                model,
                &raw_context,
                caller,
                &self.facade_deps(),
            ),
        })
    }

    /// `complete`: one non-streamed response, through the transport when bound and the facade
    /// otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`STREAM_UNAVAILABLE`] when the call has neither a bound transport nor a Tokio runtime
    /// context to block on, or when `options` is not a stream-options object. A refusal rather than a
    /// fabricated message, because a caller that received an empty assistant message would read it as
    /// a model that answered nothing.
    pub fn complete(
        &self,
        model: &Model,
        context: &dpi_ai_core::context::Context,
        options: Option<&JsonValue>,
    ) -> Result<AssistantMessage, String> {
        let options = stream_options_from(options)?;
        let raw_context = context.clone();
        let context = dpi_ai_core::context::TranscriptContext::normalize(context.clone());
        let model = model.clone();
        let pending_model = model.clone();
        // The call arrives on the extension's own thread as a synchronous host call, so the
        // future is driven with `block_on`. Blocking a tokio worker would stall unrelated tasks;
        // blocking this one stalls only the extension that asked, which is what waiting for its
        // own request means - the same arrangement `SessionModels::complete` documents.
        let message = if let Some((transport, _handle)) = self.transport.clone() {
            self.block_on(async move {
                let source = transport.stream(&model, context, options).await;
                loop {
                    // The events are drained so the stream's queue does not grow; the terminal
                    // result is the answer.
                    if source.next().is_some() {
                        continue;
                    }
                    if source.is_finished() {
                        return source.result();
                    }
                    tokio::task::yield_now().await;
                }
            })?
        } else {
            let caller = caller_options(&options);
            let deps = self.facade_deps();
            self.block_on(async move {
                let stream =
                    dpi_ai::models_facade::stream_simple(&model, &raw_context, caller, &deps);
                loop {
                    if stream.next().is_some() {
                        continue;
                    }
                    if stream.is_finished() {
                        return stream.result();
                    }
                    tokio::task::yield_now().await;
                }
            })?
        };
        Ok(message.unwrap_or_else(|| Self::pending_message(&pending_model)))
    }

    /// The message `complete` answers with when a finished stream carried none: a pending assistant
    /// message for the model, which is what the original's `result` fallback is.
    fn pending_message(model: &Model) -> AssistantMessage {
        AssistantMessage::pending(
            model.api.clone(),
            model.provider.clone(),
            model.id.clone(),
            dpi_ai_core::JsNumber::new(0.0),
        )
    }

    /// A stream that reports [`STREAM_UNAVAILABLE`] as its terminal error, for a caller that needs a
    /// stream rather than a `Result` (an extension's `stream` handler has no place to put an error).
    ///
    /// This is the shape the runtime's own provider dispatch uses for a missing api implementation:
    /// the refusal arrives through the stream, which is what keeps the caller's drain loop uniform.
    #[must_use]
    pub fn refused_stream(&self, model: &Model) -> AssistantMessageEventStream {
        let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        sender.end(Some(dpi_ai::lazy::setup_error_message(
            model.api.clone(),
            model.provider.clone(),
            model.id.clone(),
            StopReason::Error,
            STREAM_UNAVAILABLE.to_owned(),
            0.0,
        )));
        stream
    }

    /// `getModelsOfType`: every model of one type, optionally for one provider.
    #[must_use]
    pub fn get_models_of_type(
        &self,
        model_type: ModelType,
        provider: Option<&str>,
    ) -> Vec<AnyModel> {
        self.runtime.get_models_of_type(model_type, provider)
    }

    /// `getAvailableOfType`: the usable models of one type.
    ///
    /// The availability pass is the runtime's, and so is the all-types answer: an image or classifier
    /// request is that pass's authenticated providers' matching catalog entries, exactly as the
    /// original's `getAllAvailable` filtered by type.
    pub async fn get_available_of_type(
        &self,
        model_type: ModelType,
        provider: Option<&str>,
    ) -> Vec<AnyModel> {
        self.runtime
            .get_available_of_type(model_type, provider)
            .await
    }

    /// `getModelOfType`.
    #[must_use]
    pub fn get_model_of_type(
        &self,
        model_type: ModelType,
        provider: &str,
        model_id: &str,
    ) -> Option<AnyModel> {
        self.runtime
            .get_model_of_type(model_type, provider, model_id)
    }

    /// `classify`: dpi-ai's auth-composing classifier entry point.
    ///
    /// The dispatch is the model's provider when that provider declares classifier implementations,
    /// and the package-wide classifier registry otherwise
    /// ([`dpi_ai::classifiers::RegistryClassifiers`]). Either way the failure is a `ClassifierResult`
    /// with `stopReason: error`, as the original's `classifierErrorResult` catches it.
    ///
    /// # Errors
    ///
    /// Returns the type refusal for a model that is not a classifier model, and
    /// [`STREAM_UNAVAILABLE`] when no runtime context can drive the call.
    pub fn classify(
        &self,
        model: &AnyModel,
        context: &dpi_ai_core::classifier::ClassifierContext,
        options: Option<&JsonValue>,
    ) -> Result<dpi_ai_core::classifier::ClassifierResult, String> {
        dpi_ai::dispatch::require_classifier_model(model).map_err(|error| error.message())?;
        let AnyModel::Classifier(classifier) = model else {
            // `require_classifier_model` already refused every other type.
            return Err(format!(
                "Model {}/{} is not a classifier model",
                model.provider().as_str(),
                model.id()
            ));
        };
        let caller = caller_options_from_options(options);
        let deps = self.facade_deps();
        let provider = self.runtime.get_provider(classifier.provider.as_str());
        let declared = provider
            .as_ref()
            .is_some_and(|provider| !provider.classifiers.is_empty());
        let registry = dpi_ai::classifiers::RegistryClassifiers;
        let classifier = classifier.clone();
        let context = context.clone();
        self.block_on(async move {
            match provider {
                Some(provider) if declared => {
                    let dispatch: &dyn dpi_ai::models_facade::ClassifyDispatch = provider.as_ref();
                    dpi_ai::models_facade::classify(
                        &classifier,
                        &context,
                        &caller,
                        &deps,
                        Some(dispatch),
                    )
                    .await
                }
                _ => {
                    let dispatch: &dyn dpi_ai::models_facade::ClassifyDispatch = &registry;
                    dpi_ai::models_facade::classify(
                        &classifier,
                        &context,
                        &caller,
                        &deps,
                        Some(dispatch),
                    )
                    .await
                }
            }
        })
    }

    /// `generateImages`: dpi-ai's auth-resolving image entry point over the image registry.
    ///
    /// # Errors
    ///
    /// Returns the type refusal for a model that is not an image model, and
    /// [`STREAM_UNAVAILABLE`] when no runtime context can drive the call. Every provider-side
    /// failure is the returned `AssistantImages`' `errorMessage`, as `imageErrorResult` reports it.
    pub fn generate_images(
        &self,
        model: &AnyModel,
        context: &dpi_ai_core::image::ImagesContext,
        options: Option<&JsonValue>,
    ) -> Result<dpi_ai_core::image::AssistantImages, String> {
        let AnyModel::Image(image) = model else {
            return Err(format!(
                "Model {}/{} is not an image model",
                model.provider().as_str(),
                model.id()
            ));
        };
        let caller = caller_options_from_options(options);
        let deps = self.facade_deps();
        let request = dpi_ai::images::ImagesRequest::new(images_http_client(), now_millis());
        let image = image.clone();
        let context = context.clone();
        let dispatch = dpi_ai::images::RegistryImages;
        self.block_on(async move {
            dpi_ai::models_facade::generate_images(
                &image,
                &context,
                &caller,
                &deps,
                Some(&dispatch),
                &request,
            )
            .await
        })
    }

    /// `getProviderDisplayName`: the provider's display name, or its id.
    #[must_use]
    pub fn get_provider_display_name(&self, provider: &str) -> String {
        self.runtime
            .get_provider(provider)
            .map(|provider| provider.name.clone())
            .unwrap_or_else(|| provider.to_owned())
    }

    /// `getProviderAuth`: a provider's resolved auth, when it has one.
    ///
    /// # Errors
    ///
    /// Returns the resolution failure, as `getAuth` does: a refresh failure is a real error a caller
    /// shows, unlike [`Self::get_api_key_and_headers`].
    pub async fn get_provider_auth(
        &self,
        provider: &str,
    ) -> Result<Option<AuthResult>, ModelsError> {
        self.runtime
            .get_auth(
                dpi_ai::auth::AuthTarget::Provider(provider),
                dpi_ai::auth::AuthResolutionOverrides::default(),
            )
            .await
    }

    /// `getApiKeyForProvider`: the key, or `undefined`; never a rejection.
    pub async fn get_api_key_for_provider(&self, provider: &str) -> Option<String> {
        match self.get_provider_auth(provider).await {
            Ok(Some(resolution)) => resolution.auth.api_key,
            _ => None,
        }
    }

    /// `isUsingOAuth`.
    #[must_use]
    pub fn is_using_oauth(&self, model: &Model) -> bool {
        self.runtime.is_using_oauth(model.provider.as_str())
    }

    /// `registerProvider` with a name and a registration.
    ///
    /// # Errors
    ///
    /// Returns the runtime's refusal: an invalid registration, or one this build cannot compose.
    pub fn register_provider(&self, provider_name: &str, config: JsonValue) -> Result<(), String> {
        self.runtime.register_provider(provider_name, config)
    }

    /// `registerProvider` with a finished provider.
    ///
    /// # Errors
    ///
    /// Returns the runtime's refusal for an empty id.
    pub fn register_native_provider(
        &self,
        provider: dpi_ai::provider_registry::Provider,
    ) -> Result<(), String> {
        self.runtime.register_native_provider(provider)
    }

    /// `unregisterProvider`.
    pub fn unregister_provider(&self, provider_name: &str) {
        self.runtime.unregister_provider(provider_name);
    }

    /// `registerVirtualModel`.
    ///
    /// # Errors
    ///
    /// Returns the runtime's refusals: a blank id, or an id that belongs to a physical model.
    pub fn register_virtual_model(
        &self,
        provider_name: &str,
        registration: VirtualModelRegistration,
    ) -> Result<(), String> {
        self.runtime
            .register_virtual_model(provider_name, registration)
    }

    /// `unregisterVirtualModel`.
    pub fn unregister_virtual_model(&self, provider_name: &str, id: &str) {
        self.runtime.unregister_virtual_model(provider_name, id);
    }

    /// `getRegisteredProviderConfig`: the extension registration stored for a provider.
    #[must_use]
    pub fn get_registered_provider_config(&self, provider_name: &str) -> Option<JsonValue> {
        self.runtime.get_registered_provider_config(provider_name)
    }

    /// `getRegisteredNativeProvider`.
    #[must_use]
    pub fn get_registered_native_provider(
        &self,
        provider_name: &str,
    ) -> Option<Arc<dpi_ai::provider_registry::Provider>> {
        self.runtime.get_registered_native_provider(provider_name)
    }

    /// `getRegisteredProviderIds`.
    #[must_use]
    pub fn get_registered_provider_ids(&self) -> Vec<String> {
        self.runtime.get_registered_provider_ids()
    }

    /// `getProviderAuthStatus`, for a registration that states its own key.
    ///
    /// A registration's configured key is not in `models.json`, so the runtime's status (which reads
    /// the stored file) answers what the *file* says. This reads the registration, which is what an
    /// extension author asks about after registering. The precedence is the original's: a stored
    /// credential still wins, as `getProviderAuthStatus` decides, and the registration's key is the
    /// `configured_request_auth_status` fallback.
    #[must_use]
    pub fn get_registered_provider_auth_status(&self, provider_name: &str) -> AuthStatus {
        let status = self.runtime.get_provider_auth_status(provider_name);
        if status.source != Some(crate::core::model_runtime::AuthSource::Environment)
            && status.configured
        {
            return status;
        }
        configured_request_auth_status(
            self.runtime.config_provider(provider_name).as_ref(),
            self.runtime
                .get_registered_provider_config(provider_name)
                .as_ref(),
        )
        .unwrap_or(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stream_refusal_names_the_precondition_it_needs() {
        assert!(STREAM_UNAVAILABLE.contains("with_transport"));
        assert!(STREAM_UNAVAILABLE.contains("Tokio runtime context"));
        assert!(!STREAM_UNAVAILABLE.contains("not ported"));
    }

    /// The facade recomposes auth from the four members and spreads the rest: a caller's key, session
    /// and sampling options must all survive the trip.
    #[test]
    fn caller_options_lift_the_typed_members_and_keep_the_whole_object() {
        let options = JsonValue::parse(
            r#"{"apiKey":"k","sessionId":"s","temperature":0.5,"aspectRatio":"1:1"}"#,
        )
        .expect("json");
        let caller = caller_options_from_options(Some(&options));
        assert_eq!(caller.api_key.as_deref(), Some("k"));
        assert_eq!(caller.session_id.as_deref(), Some("s"));
        let provider_options = caller.provider_options.expect("kept");
        assert_eq!(
            provider_options
                .get("aspectRatio")
                .and_then(JsonValue::as_str),
            Some("1:1")
        );
    }

    #[test]
    fn absent_options_are_the_defaults() {
        let caller = caller_options_from_options(None);
        assert!(caller.api_key.is_none());
        assert!(caller.provider_options.is_none());
    }

    #[test]
    fn a_resolved_auth_with_no_members_is_default() {
        assert_eq!(
            ResolvedRequestAuth::default(),
            ResolvedRequestAuth::default()
        );
        assert!(ResolvedRequestAuth::default().api_key.is_none());
    }

    #[test]
    fn a_refresh_outcome_is_not_aborted_by_default() {
        assert!(!RefreshOutcome::default().aborted);
        assert!(RefreshOutcome::default().errors.is_empty());
    }
}
