// `createProvider`: the registry every provider shares, from `models.ts`.
//
// The 98 files under `providers/` are data - ids, model catalogs, auth, and which api module serves
// which model. This is the machinery they all go through, so it is the part worth porting once.
//
// Measured from the real `createProvider`:
//
//     no api/images/classifiers
//         -> throws `Provider p: at least one of "api", "images", or "classifiers" is required.`
//     name                          -> defaults to the id
//     a single api                  -> serves every model.api
//                                     (model.api=anthropic routed to the single api)
//     a map of apis                 -> picked by model.api
//     a model.api with no implementation
//         -> a terminal error event `Provider p has no API implementation for "unknown-api"`,
//            not a thrown exception, because the failure arrives through the stream
//     getModels()                   -> chat models only
//     getAllModels()                -> every model type
//
// The stream-member refusal is inside `lazy_stream`, which is why a missing implementation is an
// event rather than a throw: `Models.stream` has already handed the caller a stream by then.
//
// `refreshModels` is carried as [`ProviderRefreshModels`], which [`crate::catalog_refresh`] drives;
// `filterModels`/`filterAllModels` are the [`crate::provider_catalog`] entries' filters; and the
// deferred members are the facade's explicit refusals ([`crate::models_facade::stream_deferred`]),
// because no built-in api serves one.

use std::sync::{Arc, Mutex};

use dpi_ai_core::stream::AssistantMessageEventStream;
use dpi_ai_core::{
    AnyModel, ClassifierContext, ClassifierModel, ClassifierResult, DpiDecisionOptions, Model,
    ModelType, TranscriptContext,
};

use crate::apply_auth::ComposedRequest;
use crate::auth::ProviderAuth;
use crate::catalog_refresh::{RefreshModelsContext, RefreshableProvider};
use crate::lazy_stream::lazy_stream;
use crate::models_facade::ProviderDispatch as _;

/// A provider's streaming implementation: the per-api member set.
///
/// Both members are required because the original's `ProviderStreams` declares them required; a
/// provider that cannot stream still supplies a function that fails, which is how a keyless or
/// images-only provider looks.
pub struct ProviderStreams {
    /// `stream`.
    pub stream: StreamMember,
    /// `streamSimple`.
    pub stream_simple: StreamMember,
}

/// One stream function.
pub type StreamMember = Arc<
    dyn Fn(&Model, &TranscriptContext, ComposedRequest) -> AssistantMessageEventStream
        + Send
        + Sync,
>;

impl std::fmt::Debug for ProviderStreams {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderStreams")
            .finish_non_exhaustive()
    }
}

/// Which api modules a provider has, keyed by api id.
///
/// `Single` is the original's case where `input.api` is itself a `ProviderStreams`; `ByApi` is the
/// record keyed by model api. The distinction matters because a single api serves models whose
/// declared api would otherwise not match.
pub enum ApiImplementations {
    /// One implementation, serving every model.
    Single(Arc<ProviderStreams>),
    /// One implementation per api id.
    ByApi(dpi_ai_core::json::OrderedMap<Arc<ProviderStreams>>),
}

impl std::fmt::Debug for ApiImplementations {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Single(_) => formatter.write_str("ApiImplementations::Single"),
            Self::ByApi(map) => formatter
                .debug_tuple("ApiImplementations::ByApi")
                .field(&map.keys().collect::<Vec<_>>())
                .finish(),
        }
    }
}

impl Clone for ApiImplementations {
    /// Shares the stream members instead of copying them: they are `Arc`s, and a caller that
    /// re-wraps a provider (the remote-catalog decoration) must not end up with a second
    /// implementation that can drift from the first.
    fn clone(&self) -> Self {
        match self {
            Self::Single(streams) => Self::Single(Arc::clone(streams)),
            Self::ByApi(by_api) => {
                let mut copied = dpi_ai_core::json::OrderedMap::new();
                for (api, streams) in by_api.iter() {
                    copied.insert(api, Arc::clone(streams));
                }
                Self::ByApi(copied)
            }
        }
    }
}

impl ApiImplementations {
    /// `apiFor`: the implementation for a model, honouring the single-api case.
    #[must_use]
    pub fn for_model(&self, model: &Model) -> Option<&Arc<ProviderStreams>> {
        match self {
            Self::Single(streams) => Some(streams),
            Self::ByApi(map) => map.get(model.api.as_str()),
        }
    }

    /// The implementations, in declaration order, for the capability checks.
    #[must_use]
    pub fn all(&self) -> Vec<&Arc<ProviderStreams>> {
        match self {
            Self::Single(streams) => vec![streams],
            Self::ByApi(map) => map.iter().map(|(_, streams)| streams).collect(),
        }
    }
}

/// One classifier call: the model, the judged context, and the shared options.
///
/// The member closes over its transport (the client, hooks, runtime and clock) at registration, so
/// every adapter's `classify` - despite taking a different request struct - presents this one shape.
/// The future is boxed because `classify` is async and a `dyn Fn` cannot return `impl Future`.
pub type ClassifyMember = Arc<
    dyn Fn(
            &ClassifierModel,
            &ClassifierContext,
            Option<DpiDecisionOptions>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ClassifierResult> + Send>>
        + Send
        + Sync,
>;

/// Which classifier implementations a provider has, keyed by classifier api id.
///
/// The original's `classifiers` is always a record (never the single-implementation case `api`
/// allows), so this is only the map. An empty map is a provider without classification, which the
/// facade reports as `Provider <id> does not support classification`.
#[derive(Clone)]
pub struct ClassifierImplementations {
    by_api: dpi_ai_core::json::OrderedMap<ClassifyMember>,
}

impl Default for ClassifierImplementations {
    fn default() -> Self {
        Self {
            by_api: dpi_ai_core::json::OrderedMap::new(),
        }
    }
}

impl std::fmt::Debug for ClassifierImplementations {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("ClassifierImplementations")
            .field(&self.by_api.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl ClassifierImplementations {
    /// An empty map: no classifier implementations.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// One implementation per classifier api id.
    #[must_use]
    pub fn by_api(map: dpi_ai_core::json::OrderedMap<ClassifyMember>) -> Self {
        Self { by_api: map }
    }

    /// The implementation for a model, by its classifier api.
    #[must_use]
    pub fn for_model(&self, model: &ClassifierModel) -> Option<&ClassifyMember> {
        self.by_api.get(model.api.as_str())
    }

    /// Whether the provider classifies at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_api.is_empty()
    }

    /// The number of classifier implementations.
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_api.len()
    }
}

/// A dynamic provider's catalog cell: `fetchModels`' `dynamicModels`.
///
/// `None` before any refresh, `Some(models)` once one has published. The original's `createProvider`
/// keeps this in a closure variable and its two getters read it; here the cell is shared with the
/// refresh policy that writes it, because [`Provider`] is otherwise immutable.
pub type DynamicModels = Arc<Mutex<Option<Vec<AnyModel>>>>;

/// A provider's `refreshModels` policy, given the cell its in-memory update writes.
///
/// The original's dynamic providers keep their own `refreshModels` (Radius's gateway catalog is the
/// built-in one), while `createProvider`'s `fetchModels` is the generic form. Both need to change the
/// provider's catalog, which is the cell this receives.
#[async_trait::async_trait]
pub trait ProviderRefreshModels: Send + Sync {
    /// Restore `context.stored` and optionally fetch a newer catalog, publishing through `context`.
    async fn refresh_models(
        &self,
        dynamic: &DynamicModels,
        context: RefreshModelsContext<'_>,
    ) -> Result<(), String>;
}

/// `CreateProviderOptions`, as the registry needs it.
pub struct CreateProviderOptions {
    /// The provider id models are keyed by.
    pub id: String,
    /// The display name; absent means the id.
    pub name: Option<String>,
    /// The model catalog, every type.
    pub models: Vec<AnyModel>,
    /// Its auth semantics.
    pub auth: ProviderAuth,
    /// The api implementations.
    pub api: ApiImplementations,
    /// The classifier implementations, keyed by classifier api id.
    pub classifiers: ClassifierImplementations,
}

/// The refusal a provider with nothing to serve reports.
///
/// Measured verbatim, including the quotes around each member name.
#[must_use]
pub fn no_implementations_message(id: &str) -> String {
    format!("Provider {id}: at least one of \"api\", \"images\", or \"classifiers\" is required.")
}

/// The refusal for a model whose api has no implementation.
#[must_use]
pub fn no_api_implementation_message(id: &str, api: &str) -> String {
    format!("Provider {id} has no API implementation for \"{api}\"")
}

/// The refusal for a classifier model whose api has no implementation.
///
/// The failure arrives as an error `ClassifierResult`, never a throw, because `Models.classify`
/// never rejects: the original catches into `classifierErrorResult`.
#[must_use]
pub fn no_classifier_implementation_message(id: &str, api: &str) -> String {
    format!("Provider {id} has no classifier implementation for \"{api}\"")
}

/// A provider without `classify` at all, as `Models.classify` reports it.
#[must_use]
pub fn no_classification_support_message(id: &str) -> String {
    format!("Provider {id} does not support classification")
}

/// A provider, as `createProvider` builds it.
#[derive(Clone)]
pub struct Provider {
    /// The id.
    pub id: String,
    /// The display name.
    pub name: String,
    /// Its auth semantics.
    pub auth: ProviderAuth,
    /// Every baseline model, in declaration order.
    baseline_models: Vec<AnyModel>,
    /// The dynamic catalog a refresh published, replacing the baseline once known.
    dynamic_models: DynamicModels,
    /// `refreshModels`, for a provider whose catalog is not static.
    refresh: Option<Arc<dyn ProviderRefreshModels>>,
    /// The api implementations.
    pub api: ApiImplementations,
    /// The classifier implementations, keyed by classifier api id.
    pub classifiers: ClassifierImplementations,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Provider")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("all_models", &self.baseline_models.len())
            .field(
                "dynamic",
                &self.dynamic_models.lock().expect("catalog lock").is_some(),
            )
            .field("refresh", &self.refresh.is_some())
            .field("api", &self.api)
            .field("classifiers", &self.classifiers)
            .finish()
    }
}

impl Provider {
    /// `createProvider`: refuses a provider with nothing to serve, and splits the catalog.
    ///
    /// The refusal is a returned error rather than a panic because the original throws at
    /// construction, and a caller building a registry from configuration needs to report which
    /// provider was malformed rather than unwind the process.
    pub fn create(options: CreateProviderOptions) -> Result<Self, String> {
        if options.api.all().is_empty() && options.classifiers.is_empty() {
            return Err(no_implementations_message(&options.id));
        }
        Ok(Self {
            name: options.name.unwrap_or_else(|| options.id.clone()),
            id: options.id,
            auth: options.auth,
            baseline_models: options.models,
            dynamic_models: Arc::new(Mutex::new(None)),
            refresh: None,
            api: options.api,
            classifiers: options.classifiers,
        })
    }

    /// `fetchModels`/`refreshModels`: attach the policy that fills the dynamic catalog.
    #[must_use]
    pub fn with_refresh(mut self, refresh: Arc<dyn ProviderRefreshModels>) -> Self {
        self.refresh = Some(refresh);
        self
    }

    /// The cell a refresh writes, for a caller that wants to inspect the current dynamic catalog.
    #[must_use]
    pub fn dynamic_models(&self) -> &DynamicModels {
        &self.dynamic_models
    }

    /// `{...provider, id, name}`: the same provider under another id and display name.
    ///
    /// `radiusProvider({ id, name, gateway })` is a provider *factory*, so a `models.json` radius entry
    /// with its own id gets its own provider object rather than a renamed built-in. The auth, the api
    /// implementations and the classifiers are the built-in ones, which is what the original's spread
    /// keeps; only the identity differs. The models carry the provider id in each model's `provider`
    /// field, so a caller renaming a catalog must supply [`Self::with_models`] models built for the
    /// new id - this member does not rewrite them, exactly as the original's spread does not.
    #[must_use]
    pub fn with_identity(&self, id: &str, name: &str) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            ..self.clone()
        }
    }

    /// `getModels`: the chat catalog.
    #[must_use]
    pub fn models(&self) -> Vec<AnyModel> {
        self.all_models()
            .into_iter()
            .filter(|model| model.model_type() == ModelType::Chat)
            .collect()
    }

    /// `{...provider, models}`: the same provider with a different catalog.
    ///
    /// `withRemoteCatalog` spreads the provider and overrides its two model getters, so everything
    /// else about it - the id, the auth, the api implementations - is the original's. This is that
    /// spread for a decoration that computes the merged catalog up front: the chat list is rebuilt
    /// from `models` by the same `createProvider` rule, and the api implementations are shared.
    #[must_use]
    pub fn with_models(&self, models: Vec<AnyModel>) -> Self {
        Self {
            id: self.id.clone(),
            name: self.name.clone(),
            auth: self.auth.clone(),
            baseline_models: models,
            // A new baseline starts without a dynamic overlay: the original's decoration answers
            // the list it was built with until a refresh publishes one.
            dynamic_models: Arc::new(Mutex::new(None)),
            refresh: self.refresh.as_ref().map(Arc::clone),
            api: self.api.clone(),
            classifiers: self.classifiers.clone(),
        }
    }

    /// `getAllModels`: every model type, the dynamic catalog replacing the baseline once it exists.
    #[must_use]
    pub fn all_models(&self) -> Vec<AnyModel> {
        if let Some(dynamic) = self.dynamic_models.lock().expect("catalog lock").as_ref() {
            return dynamic.clone();
        }
        self.baseline_models.clone()
    }

    /// `stream`'s dispatch: route by api, or report a terminal error event.
    ///
    /// A model whose api has no implementation gets an error event, not a thrown exception, because
    /// the caller already holds a stream by the time dispatch happens.
    pub fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: ComposedRequest,
        simple: bool,
        cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> AssistantMessageEventStream {
        self.dispatch(
            if simple {
                crate::models_facade::StreamKind::Simple
            } else {
                crate::models_facade::StreamKind::Full
            },
            model,
            context,
            options,
            cancelled,
        )
    }

    /// `classify`'s dispatch: route by classifier api, or report an error result.
    ///
    /// A model whose api has no implementation gets an error result, not a thrown error, because
    /// `Models.classify` never rejects: the original catches into `classifierErrorResult`.
    pub async fn classify(
        &self,
        model: &ClassifierModel,
        context: &ClassifierContext,
        options: Option<DpiDecisionOptions>,
    ) -> ClassifierResult {
        let Some(member) = self.classifiers.for_model(model) else {
            return crate::dispatch::classifier_error_result(
                model,
                &no_classifier_implementation_message(&self.id, model.api.as_str()),
                false,
            );
        };
        member(model, context, options).await
    }
}

#[async_trait::async_trait]
impl RefreshableProvider for Provider {
    fn id(&self) -> &str {
        &self.id
    }

    fn auth(&self) -> &ProviderAuth {
        &self.auth
    }

    /// `refreshModels`: a static provider has none and is skipped by the refresh loop; a dynamic one
    /// delegates to its policy, which writes the shared catalog cell.
    async fn refresh_models(&self, context: RefreshModelsContext<'_>) -> Result<(), String> {
        match self.refresh.as_ref() {
            Some(refresh) => refresh.refresh_models(&self.dynamic_models, context).await,
            None => Ok(()),
        }
    }
}

#[async_trait::async_trait]
impl crate::models_facade::ClassifyDispatch for Provider {
    async fn classify(
        &self,
        model: &ClassifierModel,
        context: &ClassifierContext,
        options: Option<DpiDecisionOptions>,
    ) -> ClassifierResult {
        Provider::classify(self, model, context, options).await
    }
}

impl crate::models_facade::ProviderDispatch for Provider {
    fn dispatch(
        &self,
        kind: crate::models_facade::StreamKind,
        model: &Model,
        transcript: &TranscriptContext,
        options: ComposedRequest,
        cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> AssistantMessageEventStream {
        let Some(streams) = self.api.for_model(model) else {
            let message = no_api_implementation_message(&self.id, model.api.as_str());
            return lazy_stream(
                model,
                move || async move { Err(crate::lazy::ThrownValue::Message(message)) },
                None,
                cancelled,
                now_millis,
            );
        };
        let member = match kind {
            crate::models_facade::StreamKind::Full => Arc::clone(&streams.stream),
            crate::models_facade::StreamKind::Simple => Arc::clone(&streams.stream_simple),
        };
        let model = model.clone();
        let transcript = transcript.clone();
        member(&model, &transcript, options)
    }

    /// Every provider serves both members, because `ProviderStreams` declares both required.
    fn supports(&self, _kind: crate::models_facade::StreamKind) -> bool {
        true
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
