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
// Not ported here: `refreshModels`' network phase, `filterModels`, `filterAllModels`, and the
// deferred fetch/cancel members. Those need the model-catalog store and the deferred handle, both of
// which exist, but they are separate mechanisms from dispatch; the registry below carries the fields
// so a caller can see what is unsupported rather than inferring it from an absent member.

use std::sync::Arc;

use pi_ai_core::stream::AssistantMessageEventStream;
use pi_ai_core::{AnyModel, Model, ModelType, TranscriptContext};

use crate::apply_auth::ComposedRequest;
use crate::auth::ProviderAuth;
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
    ByApi(pi_ai_core::json::OrderedMap<Arc<ProviderStreams>>),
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

/// A provider, as `createProvider` builds it.
pub struct Provider {
    /// The id.
    pub id: String,
    /// The display name.
    pub name: String,
    /// Its auth semantics.
    pub auth: ProviderAuth,
    /// Every model, in declaration order.
    pub all_models: Vec<AnyModel>,
    /// The chat models only.
    chat_models: Vec<AnyModel>,
    /// The api implementations.
    pub api: ApiImplementations,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Provider")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("all_models", &self.all_models.len())
            .field("chat_models", &self.chat_models.len())
            .field("api", &self.api)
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
        if options.api.all().is_empty() {
            return Err(no_implementations_message(&options.id));
        }
        let chat_models = options
            .models
            .iter()
            .filter(|model| model.model_type() == ModelType::Chat)
            .cloned()
            .collect();
        Ok(Self {
            name: options.name.unwrap_or_else(|| options.id.clone()),
            id: options.id,
            auth: options.auth,
            all_models: options.models,
            chat_models,
            api: options.api,
        })
    }

    /// `getModels`: the chat catalog.
    #[must_use]
    pub fn models(&self) -> &[AnyModel] {
        &self.chat_models
    }

    /// `getAllModels`: every model type.
    #[must_use]
    pub fn all_models(&self) -> &[AnyModel] {
        &self.all_models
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
