// The built-in provider catalog: `packages/ai/src/providers/all.ts`.
//
// The original builds 43 providers from the generated model data, one module per provider carrying
// its auth, base URL and api wiring. That table is data: `providers_all_generated.rs` holds what
// `createProvider` is called with, and this module turns each entry into a [`Provider`] the way
// `builtinProviders()` does, so `--list-models` and `--model provider/id` read the catalog the
// original ships instead of inventing a model per reference.
//
// What the table carries and where it comes from:
//
//   * the ids, names and base URLs of `builtinProviders()`, in that order;
//   * the api-key auth each provider resolves: an environment-variable list (`env-api-keys.ts`) or,
//     for the four providers that differ, a flow in [`crate::provider_auth_builtin`];
//   * the OAuth flow of the ten subscription providers, through the existing loaders;
//   * the api ids of the models, from the data itself: the original's dispatch only ever looks up
//     `model.api`, so the set of apis a provider serves is the set its models declare;
//   * whether the provider was built with one api object or a map of them, which decides whether a
//     model whose api the provider does not declare still reaches its single implementation
//     (`apiFor`'s `single ?? byApi?.[model.api]`) - `openai` is the case that matters, because its
//     classifier models are served through the provider's single Responses implementation.
//
// Model data is copied as JSON (`providers_data/*.json`) rather than transcribed into Rust literals:
// `dpi-ai-core`'s `Model`, `ImageModel` and `ClassifierModel` are the same shapes, so each file
// deserialises into [`AnyModel`] and a generator bug shows up as a parse failure rather than as a
// field that silently defaulted.
//
// ## Known gaps, each a separate mechanism
//
//   * **Request-time endpoint substitution for Cloudflare** is ported for the model's base URL (the
//     account and gateway placeholders in `cloudflareStreams`), and the classifiers that use the
//     same substitution are not: `dpi-ai` has no classifier dispatch yet (see
//     `dpi-coding-agent/docs/REMAINING.md` 1.5).
//   * **Azure's `openai-completions` path** resolves the endpoint and the deployment name first
//     (`azure_openai_completions_streams`), mirroring the original's `azureStreams` wrapper: the
//     request URL comes from the caller's Azure fields and the payload's `model` is the deployment
//     name, while the catalog id stays on the model.
//   * **`refreshModels`** (Radius's gateway catalog, OpenRouter's per-key catalog, GitHub Copilot's
//     account catalog) is not here: that is the catalog-refresh path, which lives in
//     `catalog_refresh`/`models_store` and is wired by the runtime.
//   * **Default headers** are recorded in the table (`ProviderSpec::headers`) and applied by nothing:
//     no built-in provider declares one, and [`crate::provider_registry::Provider`] has no header
//     member. A provider that gains one needs the provider type to carry it first.

use std::sync::{Arc, OnceLock};

use dpi_ai_core::stream::AssistantMessageEventStream;
use dpi_ai_core::{
    AnyModel, ClassifierModel, ImageModel, Model, ProviderEnv, RequestHooks, Runtime,
    TranscriptContext, json::OrderedMap,
};

use crate::clock::Clock;

use crate::apply_auth::ComposedRequest;
use crate::auth::{ApiKeyAuth, EnvApiKeyAuth, OAuthAuth, ProviderAuth};
use crate::http::HttpClient;
use crate::oauth::OAuthContext;
use crate::provider_auth_builtin::{
    AnthropicApiKeyAuth, BedrockAuth, CloudflareAuth, CloudflareAuthKind, VertexAuth,
};
use crate::provider_bridges::RequestParts;
use crate::provider_registry::{
    ApiImplementations, ClassifierImplementations, ClassifyMember, CreateProviderOptions, Provider,
    ProviderStreams, StreamMember,
};

pub use crate::providers_all_generated::MODEL_DATA_GENERATED_AT;

/// `DEFAULT_RADIUS_GATEWAY`, which the Radius OAuth flow is parameterized by.
const DEFAULT_RADIUS_GATEWAY: &str = "https://radius.pi.dev";

/// How a provider's api key resolves.
pub enum AuthSpec {
    /// `envApiKeyAuth`: a stored key, else the first set environment variable in the provider's list.
    EnvApiKey {
        /// The display name the login prompt and the credential UI use.
        name: &'static str,
    },
    /// `anthropicApiKeyAuth`.
    AnthropicApiKey,
    /// `bedrockAuth`.
    Bedrock,
    /// `vertexAuth`.
    Vertex,
    /// `cloudflareWorkersAIAuth`.
    CloudflareWorkersAi,
    /// `cloudflareAIGatewayAuth`.
    CloudflareAiGateway,
    /// No api-key auth: the provider is OAuth only.
    None,
}

impl std::fmt::Debug for AuthSpec {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::EnvApiKey { name } => {
                return formatter.debug_tuple("EnvApiKey").field(name).finish();
            }
            Self::AnthropicApiKey => "AnthropicApiKey",
            Self::Bedrock => "Bedrock",
            Self::Vertex => "Vertex",
            Self::CloudflareWorkersAi => "CloudflareWorkersAi",
            Self::CloudflareAiGateway => "CloudflareAiGateway",
            Self::None => "None",
        };
        formatter.write_str(name)
    }
}

/// The OAuth flow a provider's `lazyOAuth` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuthFlow {
    /// `loadAnthropicOAuth`.
    Anthropic,
    /// `loadOpenAIChatGPTOAuth`.
    OpenAiChatGpt,
    /// `loadOpenAICodexOAuth`.
    OpenAiCodex,
    /// `loadGitHubCopilotOAuth`.
    GitHubCopilot,
    /// `loadOpenRouterOAuth`.
    OpenRouter,
    /// `loadKimiCodingOAuth`.
    KimiCoding,
    /// `loadMetaOAuth`.
    Meta,
    /// `loadXaiOAuth`.
    Xai,
    /// `loadRadiusOAuth`.
    Radius,
}

/// One provider's subscription auth, as `lazyOAuth` declares it.
#[derive(Clone, Copy, Debug)]
pub struct OAuthSpec {
    /// The flow to load.
    pub flow: OAuthFlow,
    /// The display name.
    pub name: &'static str,
    /// Whether access is a provider subscription.
    pub is_subscription: bool,
    /// The selector label, when it differs from the name.
    pub login_label: Option<&'static str>,
    /// The gateway a parameterized flow (Radius) talks to.
    pub gateway: Option<&'static str>,
}

/// One entry of `builtinProviders()`, as `createProvider` is called with it.
pub struct ProviderSpec {
    /// The provider id.
    pub id: &'static str,
    /// The display name.
    pub name: &'static str,
    /// The endpoint, when the provider declares one instead of relying on each model's.
    pub base_url: Option<&'static str>,
    /// Default request headers.
    pub headers: &'static [(&'static str, &'static str)],
    /// The environment variables its api key may come from, in resolution order.
    pub env_vars: &'static [&'static str],
    /// How its api key resolves.
    pub auth: AuthSpec,
    /// Its subscription auth, when it has one.
    pub oauth: Option<OAuthSpec>,
    /// The api ids its models declare, sorted.
    pub apis: &'static [&'static str],
    /// Whether `api` was one implementation rather than a map keyed by api.
    pub single_api: bool,
    /// The models, as the original's own JSON.
    pub models_json: &'static str,
}

impl std::fmt::Debug for ProviderSpec {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderSpec")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("apis", &self.apis)
            .field("single_api", &self.single_api)
            .finish_non_exhaustive()
    }
}

/// Every built-in provider, in `builtinProviders()` order.
#[must_use]
pub fn provider_specs() -> &'static [ProviderSpec] {
    crate::providers_all_generated::PROVIDERS
}

/// The model data, parsed once. Each provider's entry is in `getAllBuiltinModels` order.
fn catalog() -> &'static Vec<Vec<AnyModel>> {
    static CATALOG: OnceLock<Vec<Vec<AnyModel>>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        provider_specs()
            .iter()
            .map(|spec| {
                serde_json::from_str::<Vec<AnyModel>>(spec.models_json).unwrap_or_else(|error| {
                    panic!(
                        "generated model data for {} does not parse: {error}",
                        spec.id
                    )
                })
            })
            .collect()
    })
}

/// One provider's parsed models, or `None` for an id the catalog does not have.
fn models_of(provider_id: &str) -> Option<&'static [AnyModel]> {
    let index = provider_specs()
        .iter()
        .position(|spec| spec.id == provider_id)?;
    Some(&catalog()[index])
}

/// A provider's spec, or `None` for an id the catalog does not have.
#[must_use]
pub fn provider_spec(provider_id: &str) -> Option<&'static ProviderSpec> {
    provider_specs().iter().find(|spec| spec.id == provider_id)
}

/// `getBuiltinProviders`: every provider id, in catalog order.
#[must_use]
pub fn get_builtin_providers() -> Vec<&'static str> {
    provider_specs().iter().map(|spec| spec.id).collect()
}

/// `radiusProvider`: the Radius gateway provider, built for a configured id and gateway.
///
/// The original composes `streams = piMessagesApi()` and `classifiers = piDecisionApi()` and, for a
/// custom gateway, drops the shipped baseline catalog (the default gateway keeps
/// `Object.values(RADIUS_MODELS)`). `refreshModels` - the persisted, dynamically refreshed gateway
/// catalog - is the catalog-refresh path in [`crate::catalog_refresh`], not part of construction, so
/// it is not wired here; the catalog this returns is the baseline the original starts from.
///
/// `gateway` is expected already normalized by [`crate::radius_config::normalize_radius_gateway_url`],
/// which is what `configureRadiusProviders` applies (`config.baseUrl.replace(/\/v1\/?$/u, "")`).
#[must_use]
pub fn radius_provider(
    transport: &BuiltinTransport,
    id: &str,
    name: &str,
    gateway: &str,
) -> Option<Provider> {
    let spec = provider_spec("radius")?;
    let mut map: OrderedMap<Arc<ProviderStreams>> = OrderedMap::new();
    map.insert("pi-messages".to_string(), dpi_messages_streams(transport));
    let baseline = if gateway == DEFAULT_RADIUS_GATEWAY {
        get_all_builtin_models("radius")
    } else {
        // A custom gateway owns its catalog: the shipped baseline is for the default gateway only.
        Vec::new()
    };
    Provider::create(CreateProviderOptions {
        id: id.to_string(),
        name: Some(name.to_string()),
        models: baseline,
        auth: auth_for(spec, transport),
        api: ApiImplementations::ByApi(map),
        classifiers: classifiers_for(spec, transport),
    })
    .ok()
    .map(|provider| provider.with_refresh(radius_refresh(id, gateway, Arc::clone(&transport.http))))
}

/// `radiusProvider`'s `refreshModels`: the persisted gateway catalog, then the gateway's own config.
///
/// Four steps, in the original's order:
///
///   1. a stored entry restores its chat and classifier models, replacing the baseline;
///   2. with no stored entry, a legacy OAuth credential's `gatewayConfig` is imported;
///   3. the network phase fetches `GET <gateway>/v1/config` with the credential's key;
///   4. the fetched models replace the baseline (Radius org owners can disable models, so this is a
///      replace, not an overlay).
///
/// The in-memory update writes the shared dynamic cell, which is why the fetch uses the same
/// `publish` the original's `update` callback does.
struct RadiusRefresh {
    id: String,
    gateway: String,
    http: Arc<dyn HttpClient>,
}

fn radius_refresh(
    id: &str,
    gateway: &str,
    http: Arc<dyn HttpClient>,
) -> Arc<dyn crate::provider_registry::ProviderRefreshModels> {
    Arc::new(RadiusRefresh {
        id: id.to_string(),
        gateway: gateway.to_string(),
        http,
    })
}

#[async_trait::async_trait]
impl crate::provider_registry::ProviderRefreshModels for RadiusRefresh {
    async fn refresh_models(
        &self,
        dynamic: &crate::provider_registry::DynamicModels,
        context: crate::catalog_refresh::RefreshModelsContext<'_>,
    ) -> Result<(), String> {
        if let Some(stored) = context.stored.clone() {
            let restored: Vec<AnyModel> = stored
                .models
                .into_iter()
                .filter(|model| {
                    model.provider().as_str() == self.id
                        && matches!(
                            model.model_type(),
                            dpi_ai_core::ModelType::Chat | dpi_ai_core::ModelType::Classifier
                        )
                })
                .collect();
            let cell = Arc::clone(dynamic);
            let published = context
                .publish
                .publish(crate::catalog_refresh::ModelsPublication {
                    persist: None,
                    update: Some(Box::new(move || {
                        *cell.lock().expect("catalog lock") = Some(restored);
                    })),
                })
                .await;
            if !published {
                return Ok(());
            }
        }

        // `getRadiusModels(id, credential)`: catalogs cached by the pre-ModelsStore implementation.
        if context.stored.is_none()
            && let Some(credential) = context.credential.as_ref()
            && let crate::auth::Credential::OAuth {
                refresh,
                access,
                expires,
                extra,
            } = credential
        {
            let oauth = crate::auth::OAuthCredential {
                refresh: refresh.clone(),
                access: access.clone(),
                expires: *expires,
                extra: extra.clone(),
            };
            let legacy: Vec<AnyModel> =
                crate::radius_config::get_radius_models(&self.id, Some(&oauth))
                    .into_iter()
                    .map(AnyModel::Chat)
                    .collect();
            if !legacy.is_empty() {
                let cell = Arc::clone(dynamic);
                let published = context
                    .publish
                    .publish(crate::catalog_refresh::ModelsPublication {
                        persist: Some(Some(crate::models_store::ModelsStoreEntry::new(
                            legacy.clone(),
                        ))),
                        update: Some(Box::new(move || {
                            *cell.lock().expect("catalog lock") = Some(legacy);
                        })),
                    })
                    .await;
                if !published {
                    return Ok(());
                }
            }
        }

        if !context.allow_network || (context.cancelled)() {
            return Ok(());
        }
        let api_key = match context.credential.as_ref() {
            Some(crate::auth::Credential::OAuth { access, .. }) => Some(access.as_str()),
            Some(crate::auth::Credential::ApiKey { key, .. }) => key.as_deref(),
            None => None,
        };
        let config = crate::radius_config::load_radius_gateway_config(
            &self.gateway,
            api_key,
            self.http.as_ref(),
        )
        .await?;
        if (context.cancelled)() {
            return Ok(());
        }
        let refreshed = crate::radius_config::get_radius_all_models_from_config(&self.id, &config);
        let cell = Arc::clone(dynamic);
        let published = refreshed.clone();
        context
            .publish
            .publish(crate::catalog_refresh::ModelsPublication {
                persist: Some(Some(crate::models_store::ModelsStoreEntry::new(refreshed))),
                update: Some(Box::new(move || {
                    *cell.lock().expect("catalog lock") = Some(published);
                })),
            })
            .await;
        Ok(())
    }
}

/// `getBuiltinModelDataGeneratedAt`: when the catalog data was generated.
#[must_use]
pub fn get_builtin_model_data_generated_at() -> Option<f64> {
    Some(MODEL_DATA_GENERATED_AT)
}

/// `getBuiltinModels`: one provider's chat models.
#[must_use]
pub fn get_builtin_models(provider_id: &str) -> Vec<Model> {
    get_all_builtin_models(provider_id)
        .into_iter()
        .filter_map(|model| match model {
            AnyModel::Chat(chat) => Some(chat),
            _ => None,
        })
        .collect()
}

/// `getBuiltinImageModels`: one provider's image models.
#[must_use]
pub fn get_builtin_image_models(provider_id: &str) -> Vec<ImageModel> {
    get_all_builtin_models(provider_id)
        .into_iter()
        .filter_map(|model| match model {
            AnyModel::Image(image) => Some(image),
            _ => None,
        })
        .collect()
}

/// `getBuiltinClassifierModels`: one provider's classifier models.
#[must_use]
pub fn get_builtin_classifier_models(provider_id: &str) -> Vec<ClassifierModel> {
    get_all_builtin_models(provider_id)
        .into_iter()
        .filter_map(|model| match model {
            AnyModel::Classifier(classifier) => Some(classifier),
            _ => None,
        })
        .collect()
}

/// `getAllBuiltinModels`: every model of one provider, chat then image then classifier.
#[must_use]
pub fn get_all_builtin_models(provider_id: &str) -> Vec<AnyModel> {
    models_of(provider_id)
        .map(<[AnyModel]>::to_vec)
        .unwrap_or_default()
}

/// `getBuiltinModel`: one chat model by provider and id.
#[must_use]
pub fn get_builtin_model(provider_id: &str, model_id: &str) -> Option<Model> {
    get_builtin_models(provider_id)
        .into_iter()
        .find(|model| model.id == model_id)
}

/// `getBuiltinImageModel`: one image model by provider and id.
#[must_use]
pub fn get_builtin_image_model(provider_id: &str, model_id: &str) -> Option<ImageModel> {
    get_builtin_image_models(provider_id)
        .into_iter()
        .find(|model| model.id == model_id)
}

/// `getBuiltinClassifierModel`: one classifier model by provider and id.
#[must_use]
pub fn get_builtin_classifier_model(provider_id: &str, model_id: &str) -> Option<ClassifierModel> {
    get_builtin_classifier_models(provider_id)
        .into_iter()
        .find(|model| model.id == model_id)
}

/// The transport every built-in provider's streams share: the original's `fetch`, clock and hooks,
/// plus what the OAuth flows and the Codex transport need.
pub struct BuiltinTransport {
    /// The client requests go through.
    pub http: Arc<dyn HttpClient>,
    /// The clock request timestamps and signatures read.
    pub clock: Clock,
    /// The caller's hooks.
    pub hooks: RequestHooks,
    /// The runtime description a `User-Agent` reads.
    pub runtime: Option<Runtime>,
    /// The OAuth flows' dependencies.
    pub oauth: OAuthContext,
    /// The Codex websocket transport, when the host has one.
    pub websocket: Option<Arc<dyn crate::codex::WebSocketTransport>>,
    /// The sleeper the Codex retry loop waits on.
    pub sleeper: Arc<dyn crate::retry::Sleeper>,
}

impl BuiltinTransport {
    /// A transport over `http` with the host clock, no hooks and no runtime description.
    #[must_use]
    pub fn new(http: Arc<dyn HttpClient>) -> Self {
        let clock = Clock::host();
        Self {
            oauth: OAuthContext::new(Arc::clone(&http)).with_clock(clock.clone()),
            http,
            clock,
            hooks: RequestHooks::default(),
            runtime: None,
            websocket: None,
            sleeper: Arc::new(crate::retry::TokioSleeper),
        }
    }

    /// The same transport with hooks.
    #[must_use]
    pub fn with_hooks(mut self, hooks: RequestHooks) -> Self {
        self.hooks = hooks;
        self
    }

    /// The same transport with a runtime description.
    #[must_use]
    pub fn with_runtime(mut self, runtime: Runtime) -> Self {
        self.runtime = Some(runtime);
        self
    }
}

impl std::fmt::Debug for BuiltinTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BuiltinTransport")
            .field("clock", &self.clock)
            .field("runtime", &self.runtime)
            .finish_non_exhaustive()
    }
}

/// `builtinProviders()`: every built-in provider, freshly constructed.
#[must_use]
pub fn builtin_providers(transport: &BuiltinTransport) -> Vec<Arc<Provider>> {
    provider_specs()
        .iter()
        .map(|spec| Arc::new(provider_for(spec, transport)))
        .collect()
}

/// One built-in provider by id, or `None` for an id the catalog does not have.
#[must_use]
pub fn builtin_provider(provider_id: &str, transport: &BuiltinTransport) -> Option<Arc<Provider>> {
    provider_spec(provider_id).map(|spec| Arc::new(provider_for(spec, transport)))
}

/// `builtinModels()`' provider half: the built-ins registered in a catalog, in catalog order.
///
/// Each entry carries the provider's own availability policy, which is what makes the catalog's
/// `getAvailable`/`getAllAvailable` hide the same models the original hides.
#[must_use]
pub fn builtin_catalog(transport: &BuiltinTransport) -> crate::provider_catalog::Catalog {
    let mut catalog = crate::provider_catalog::Catalog::new();
    for spec in provider_specs() {
        catalog.set_provider(crate::provider_catalog::CatalogEntry {
            provider: Arc::new(provider_for(spec, transport)),
            filters: filters_for(spec),
        });
    }
    catalog
}

/// `filterModels`/`filterAllModels`: the credential-specific availability each provider declares.
///
/// Only two built-ins declare either, and the original's rules are:
///
///   * `openai`'s `filterAllModels` drops classifier models for an OAuth credential, because the
///     Decisions API rejects a ChatGPT subscription token; an api key keeps them.
///   * `github-copilot`'s `filterModels` keeps only the chat ids the account's `/models` catalog
///     recorded, and only for an OAuth credential with such a list; `filterAllModels` uses the
///     classifiers list for classifier models and the chat list for everything else.
///
/// `openrouter` and `radius` declare no static filter: their catalog is the dynamically refreshed
/// one (`personalizeOpenRouterCatalog`, the Radius gateway config), not a credential allow-list.
fn filters_for(spec: &'static ProviderSpec) -> crate::provider_catalog::CatalogFilters {
    use crate::provider_catalog::{CatalogFilter, CatalogFilters};
    match spec.id {
        "openai" => CatalogFilters {
            filter: None,
            filter_all: Some(Arc::new(openai_filter_all) as CatalogFilter),
        },
        "github-copilot" => CatalogFilters {
            filter: Some(Arc::new(copilot_filter_models) as CatalogFilter),
            filter_all: Some(Arc::new(copilot_filter_all_models) as CatalogFilter),
        },
        _ => CatalogFilters::default(),
    }
}

/// `openaiProvider`'s `filterAllModels`: OAuth tokens only reach the Responses API.
fn openai_filter_all(
    models: &[AnyModel],
    _all_types: bool,
    credential: Option<&crate::auth::Credential>,
) -> Vec<AnyModel> {
    if matches!(credential, Some(crate::auth::Credential::OAuth { .. })) {
        return models
            .iter()
            .filter(|model| model.model_type() != dpi_ai_core::ModelType::Classifier)
            .cloned()
            .collect();
    }
    models.to_vec()
}

/// `accountModelIds`: an OAuth credential's recorded id list, or `None` when it has none.
fn account_model_ids(
    credential: Option<&crate::auth::Credential>,
    key: &str,
) -> Option<std::collections::HashSet<String>> {
    let crate::auth::Credential::OAuth { extra, .. } = credential? else {
        return None;
    };
    let ids = extra.get(key)?.as_array()?;
    if !ids.iter().all(|id| id.as_str().is_some()) {
        return None;
    }
    Some(
        ids.iter()
            .filter_map(dpi_ai_core::json::JsonValue::as_str)
            .map(str::to_string)
            .collect(),
    )
}

/// `githubCopilotProvider`'s `filterModels`: the account's chat allow-list.
fn copilot_filter_models(
    models: &[AnyModel],
    _all_types: bool,
    credential: Option<&crate::auth::Credential>,
) -> Vec<AnyModel> {
    let Some(available) = account_model_ids(credential, "availableModelIds") else {
        return models.to_vec();
    };
    models
        .iter()
        .filter(|model| available.contains(model.id()))
        .cloned()
        .collect()
}

/// `githubCopilotProvider`'s `filterAllModels`: chat and classifier lists, separately.
fn copilot_filter_all_models(
    models: &[AnyModel],
    _all_types: bool,
    credential: Option<&crate::auth::Credential>,
) -> Vec<AnyModel> {
    let chat = account_model_ids(credential, "availableModelIds");
    let classifiers = account_model_ids(credential, "availableClassifierModelIds");
    models
        .iter()
        .filter(|model| {
            let available = if model.model_type() == dpi_ai_core::ModelType::Classifier {
                classifiers.as_ref()
            } else {
                chat.as_ref()
            };
            available.is_none_or(|available| available.contains(model.id()))
        })
        .cloned()
        .collect()
}

/// One provider, as `createProvider` builds it.
fn provider_for(spec: &'static ProviderSpec, transport: &BuiltinTransport) -> Provider {
    let parts = Arc::new(RequestParts {
        http: Arc::clone(&transport.http),
        clock: transport.clock.clone(),
        hooks: transport.hooks.clone(),
        runtime: transport.runtime.clone(),
    });
    let adapter = Arc::new(crate::openai_completions_provider::AdapterContext {
        http: Arc::clone(&transport.http),
        clock: transport.clock.clone(),
        hooks: transport.hooks.clone(),
        runtime: transport.runtime.clone(),
    });
    let api = if spec.single_api {
        // `apiFor`'s `single ?? byApi?.[model.api]`: one implementation serves every model, including
        // one whose declared api the provider never names (`openai`'s classifier models).
        let first = spec.apis.first().copied().unwrap_or_default();
        let streams = streams_for(spec, first, transport, &parts, &adapter)
            .unwrap_or_else(|| unimplemented_streams(spec.id));
        ApiImplementations::Single(streams)
    } else {
        let mut map: OrderedMap<Arc<ProviderStreams>> = OrderedMap::new();
        for api in spec.apis {
            if let Some(streams) = streams_for(spec, api, transport, &parts, &adapter) {
                map.insert((*api).to_string(), streams);
            }
        }
        ApiImplementations::ByApi(map)
    };
    let provider = Provider::create(CreateProviderOptions {
        id: spec.id.to_string(),
        name: Some(spec.name.to_string()),
        models: get_all_builtin_models(spec.id),
        auth: auth_for(spec, transport),
        api,
        classifiers: classifiers_for(spec, transport),
    })
    .expect("a built-in provider declares at least one implementation");
    // `radiusProvider`'s catalogue is the gateway's, so the built-in `radius` gets its refresh
    // policy here; every other built-in is static and has none.
    if spec.id == "radius" {
        return provider.with_refresh(radius_refresh(
            spec.id,
            DEFAULT_RADIUS_GATEWAY,
            Arc::clone(&transport.http),
        ));
    }
    provider
}

/// `classifiers`: the classifier implementations a provider composes.
///
/// The original composes these per provider, and only the providers below have a `classifiers`
/// member at all:
///
///   * `openai` -> `openai-decisions`;
///   * `github-copilot` -> `openai-decisions` and `typesafe-system-one`, both under `copilotV1`;
///   * `opencode`, `openrouter` and `typesafe` -> `typesafe-system-one`;
///   * `cloudflare-workers-ai` -> `cloudflare-workers-ai-system-one`, under `cloudflareClassifier`;
///   * `radius` -> `pi-decision`.
///
/// The spec's api set is the models' apis, which for several providers includes a classifier api
/// the provider serves through `classifiers` rather than `api`; the map is therefore a table, not a
/// scan of `spec.apis`. A provider not listed has no classifier implementation, which the facade
/// reports as `Provider <id> does not support classification`.
fn classifiers_for(
    spec: &'static ProviderSpec,
    transport: &BuiltinTransport,
) -> ClassifierImplementations {
    let mut map: OrderedMap<ClassifyMember> = OrderedMap::new();
    match spec.id {
        "openai" => {
            map.insert(
                "openai-decisions".to_string(),
                crate::openai_decisions::classify_member(classifier_request(transport)),
            );
        }
        "github-copilot" => {
            map.insert(
                "openai-decisions".to_string(),
                copilot_v1(crate::openai_decisions::classify_member(
                    classifier_request(transport),
                )),
            );
            map.insert(
                "typesafe-system-one".to_string(),
                copilot_v1(crate::typesafe_system_one::classify_member(
                    classifier_call(transport),
                )),
            );
        }
        "opencode" | "openrouter" | "typesafe" => {
            map.insert(
                "typesafe-system-one".to_string(),
                crate::typesafe_system_one::classify_member(classifier_call(transport)),
            );
        }
        "cloudflare-workers-ai" => {
            map.insert(
                "cloudflare-workers-ai-system-one".to_string(),
                cloudflare_classifier(crate::cloudflare_workers_ai_system_one::classify_member(
                    classifier_call(transport),
                )),
            );
        }
        "radius" => {
            map.insert(
                "pi-decision".to_string(),
                crate::dpi_decision::classify_member(classifier_request(transport)),
            );
        }
        _ => {}
    }
    if map.is_empty() {
        return ClassifierImplementations::empty();
    }
    ClassifierImplementations::by_api(map)
}

/// The shared options the `openai-decisions` and `pi-decision` adapters take.
fn classifier_request(transport: &BuiltinTransport) -> crate::dpi_decision::ClassifierRequest {
    crate::dpi_decision::ClassifierRequest {
        http: Arc::clone(&transport.http),
        hooks: transport.hooks.clone(),
        runtime: transport.runtime.clone(),
        timestamp: 0.0,
    }
}

/// The shared options the System One adapters take.
fn classifier_call(transport: &BuiltinTransport) -> crate::classifier_shared::ClassifierCall {
    crate::classifier_shared::ClassifierCall {
        http: Arc::clone(&transport.http),
        hooks: transport.hooks.clone(),
        runtime: transport.runtime.clone(),
        timestamp: 0.0,
    }
}

/// `copilotV1`: Copilot serves its classifier APIs under `/v1`, while its chat APIs have no version
/// prefix, so the prefix is added per request rather than to the catalog base URL.
fn copilot_v1(classifier: ClassifyMember) -> ClassifyMember {
    Arc::new(move |model, context, options| {
        let mut model = model.clone();
        model.base_url = format!("{}/v1", model.base_url.trim_end_matches('/'));
        classifier(&model, context, options)
    })
}

/// `cloudflareClassifier`: substitute the account and gateway placeholders before dispatch, the
/// classifier counterpart of [`cloudflare_streams`].
fn cloudflare_classifier(classifier: ClassifyMember) -> ClassifyMember {
    Arc::new(move |model, context, options| {
        let env = options
            .as_ref()
            .and_then(|options| options.request.env.as_ref());
        let resolved = resolve_cloudflare_classifier_model(model, env);
        classifier(&resolved, context, options)
    })
}

/// `resolveCloudflareModel` for a classifier model: the same two placeholders, same fallback.
fn resolve_cloudflare_classifier_model(
    model: &ClassifierModel,
    env: Option<&ProviderEnv>,
) -> ClassifierModel {
    let Some(env) = env else {
        return model.clone();
    };
    let mut base_url = model.base_url.clone();
    for (name, placeholder) in [
        ("CLOUDFLARE_ACCOUNT_ID", "{CLOUDFLARE_ACCOUNT_ID}"),
        ("CLOUDFLARE_GATEWAY_ID", "{CLOUDFLARE_GATEWAY_ID}"),
    ] {
        if let Some(value) = env.get(name) {
            base_url = base_url.replace(placeholder, value);
        }
    }
    if base_url == model.base_url {
        return model.clone();
    }
    let mut resolved = model.clone();
    resolved.base_url = base_url;
    resolved
}

/// `auth`: the api-key flow the provider names plus its OAuth flow, when it has one.
fn auth_for(spec: &'static ProviderSpec, transport: &BuiltinTransport) -> ProviderAuth {
    let api_key: Option<Arc<dyn ApiKeyAuth>> = match spec.auth {
        AuthSpec::EnvApiKey { name } => Some(Arc::new(EnvApiKeyAuth::new(
            name,
            spec.env_vars.iter().map(|name| (*name).to_string()),
        ))),
        AuthSpec::AnthropicApiKey => Some(Arc::new(AnthropicApiKeyAuth)),
        AuthSpec::Bedrock => Some(Arc::new(BedrockAuth)),
        AuthSpec::Vertex => Some(Arc::new(VertexAuth)),
        AuthSpec::CloudflareWorkersAi => {
            Some(Arc::new(CloudflareAuth::new(CloudflareAuthKind::WorkersAi)))
        }
        AuthSpec::CloudflareAiGateway => {
            Some(Arc::new(CloudflareAuth::new(CloudflareAuthKind::AiGateway)))
        }
        AuthSpec::None => None,
    };
    ProviderAuth {
        api_key,
        oauth: spec.oauth.map(|oauth| oauth_auth(spec, oauth, transport)),
    }
}

/// The OAuth flow `lazyOAuth` loads.
fn oauth_auth(
    spec: &'static ProviderSpec,
    oauth: OAuthSpec,
    transport: &BuiltinTransport,
) -> Arc<dyn OAuthAuth> {
    use crate::oauth::load;
    match oauth.flow {
        OAuthFlow::Anthropic => load::load_anthropic_oauth(&transport.oauth),
        OAuthFlow::OpenAiChatGpt => load::load_openai_chatgpt_oauth(&transport.oauth),
        OAuthFlow::OpenAiCodex => load::load_openai_codex_oauth(&transport.oauth),
        OAuthFlow::GitHubCopilot => {
            // The original tests a model id against the shipped Copilot catalog; that catalog is the
            // provider's own models here, so the policy rule keeps its data.
            load::load_github_copilot_oauth(
                &transport.oauth,
                get_all_builtin_models(spec.id)
                    .into_iter()
                    .map(|model| model.id().to_string()),
            )
        }
        OAuthFlow::OpenRouter => load::load_openrouter_oauth(&transport.oauth),
        OAuthFlow::KimiCoding => load::load_kimi_coding_oauth(&transport.oauth),
        OAuthFlow::Meta => load::load_meta_oauth(&transport.oauth),
        OAuthFlow::Xai => load::load_xai_oauth(&transport.oauth),
        OAuthFlow::Radius => load::load_radius_oauth(
            &transport.oauth,
            oauth.name,
            oauth.gateway.unwrap_or(DEFAULT_RADIUS_GATEWAY),
        ),
    }
}

/// The stream functions of one api, or `None` when this crate has no adapter for it.
///
/// `spec_id` selects the provider-level wrapper the original applies around an api: Azure resolves
/// its endpoint and deployment name on the `openai-completions` path (`azureStreams`), Cloudflare
/// substitutes account placeholders. A plain api takes the bridge unchanged.
fn streams_for(
    spec: &'static ProviderSpec,
    api: &str,
    transport: &BuiltinTransport,
    parts: &Arc<RequestParts>,
    adapter: &Arc<crate::openai_completions_provider::AdapterContext>,
) -> Option<Arc<ProviderStreams>> {
    use crate::provider_bridges as bridges;
    let streams = match api {
        "openai-completions" => {
            if spec.id == "azure" {
                crate::openai_completions_provider::azure_openai_completions_streams(Arc::clone(
                    adapter,
                ))
            } else {
                crate::openai_completions_provider::openai_completions_streams(Arc::clone(adapter))
            }
        }
        "anthropic-messages" => bridges::anthropic_streams(Arc::clone(parts)),
        "openai-responses" => bridges::openai_responses_streams(Arc::clone(parts)),
        "mistral-conversations" => bridges::mistral_streams(Arc::clone(parts)),
        "google-generative-ai" => bridges::google_generative_ai_streams(Arc::clone(parts)),
        "google-vertex" => bridges::google_vertex_streams(Arc::clone(parts)),
        "azure-openai-responses" => bridges::azure_openai_responses_streams(Arc::clone(parts)),
        "bedrock-converse-stream" => crate::bedrock::bedrock_streams(Arc::clone(parts)),
        "openai-codex-responses" => codex_streams(transport),
        "pi-messages" => dpi_messages_streams(transport),
        _ => return None,
    };
    let streams = if spec.serves_cloudflare_endpoints() {
        cloudflare_streams(streams)
    } else {
        streams
    };
    // `withOpenCodeSessionHeader(api)`: every one of OpenCode's four apis carries the routing header.
    Some(if spec.id == "opencode" {
        crate::opencode_headers::with_opencode_session_header(streams)
    } else {
        streams
    })
}

impl ProviderSpec {
    /// Whether the provider's endpoints carry Cloudflare's account/gateway placeholders.
    fn serves_cloudflare_endpoints(&self) -> bool {
        matches!(
            self.auth,
            AuthSpec::CloudflareWorkersAi | AuthSpec::CloudflareAiGateway
        )
    }
}

/// A stream for an api this crate serves with no stream implementation.
///
/// The original has the same hole: a provider built with `classifiers` only (`typesafe`) or a model
/// of a type the api map does not name has no `apiFor` entry, and `stream()` answers the terminal
/// error [`crate::provider_registry::no_api_implementation_message`]. The member is needed only so
/// `createProvider` sees an implementation, exactly as the classifier map does in the original.
fn unimplemented_streams(provider_id: &'static str) -> Arc<ProviderStreams> {
    let member: StreamMember = Arc::new(
        move |model: &Model, _transcript: &TranscriptContext, _composed: ComposedRequest| {
            let message = crate::provider_registry::no_api_implementation_message(
                provider_id,
                model.api.as_str(),
            );
            crate::lazy_stream::lazy_stream(
                model,
                move || async move { Err(crate::lazy::ThrownValue::Message(message)) },
                None,
                None,
                now_millis,
            )
        },
    );
    Arc::new(ProviderStreams {
        stream: Arc::clone(&member),
        stream_simple: member,
    })
}

/// `ProviderStreams` for `openai-codex-responses`.
fn codex_streams(transport: &BuiltinTransport) -> Arc<ProviderStreams> {
    let stream_transport = (
        Arc::clone(&transport.http),
        transport.clock.clone(),
        transport.hooks.clone(),
        transport.runtime.clone(),
        transport.websocket.as_ref().map(Arc::clone),
        Arc::clone(&transport.sleeper),
    );
    let simple_transport = stream_transport.clone();
    let stream: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let options: Option<dpi_ai_core::OpenAICodexResponsesOptions> =
                match options_of(&composed) {
                    Ok(options) => options,
                    Err(message) => return failing(message, model),
                };
            let (http, clock, hooks, runtime, websocket, sleeper) = stream_transport.clone();
            let request = crate::codex::CodexRequest {
                http,
                websocket,
                clock,
                hooks,
                runtime,
                sleeper,
            };
            crate::codex::stream(model, &context_of(transcript), options.as_ref(), &request)
        },
    );
    let stream_simple: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let (http, clock, hooks, runtime, websocket, sleeper) = simple_transport.clone();
            let simple = composed.simple_options();
            let options = crate::codex::simple_options(
                model,
                &simple,
                composed.api_key.clone(),
                crate::estimate::estimate_context_tokens(&transcript.messages).tokens,
            );
            let options = match options {
                Ok(options) => options,
                Err(message) => return failing(message, model),
            };
            let request = crate::codex::CodexRequest {
                http,
                websocket,
                clock,
                hooks,
                runtime,
                sleeper,
            };
            crate::codex::stream(model, &context_of(transcript), Some(&options), &request)
        },
    );
    Arc::new(ProviderStreams {
        stream,
        stream_simple,
    })
}

/// `ProviderStreams` for `pi-messages`.
fn dpi_messages_streams(transport: &BuiltinTransport) -> Arc<ProviderStreams> {
    let stream_transport = (
        Arc::clone(&transport.http),
        transport.clock.clone(),
        transport.hooks.clone(),
        transport.runtime.clone(),
    );
    let simple_transport = stream_transport.clone();
    let stream: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let options: Option<dpi_ai_core::DpiMessagesOptions> = match options_of(&composed) {
                Ok(options) => options,
                Err(message) => return failing(message, model),
            };
            let (http, clock, hooks, runtime) = stream_transport.clone();
            let request = crate::dpi_messages::DpiMessagesRequest {
                http,
                clock,
                hooks,
                runtime,
            };
            crate::dpi_messages::stream(model, &context_of(transcript), options.as_ref(), &request)
        },
    );
    let stream_simple: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let (http, clock, hooks, runtime) = simple_transport.clone();
            let options = crate::dpi_messages::merge_simple_options(&composed.simple_options());
            let request = crate::dpi_messages::DpiMessagesRequest {
                http,
                clock,
                hooks,
                runtime,
            };
            crate::dpi_messages::stream(model, &context_of(transcript), Some(&options), &request)
        },
    );
    Arc::new(ProviderStreams {
        stream,
        stream_simple,
    })
}

/// `cloudflareStreams`: substitute the account and gateway placeholders before dispatch.
fn cloudflare_streams(inner: Arc<ProviderStreams>) -> Arc<ProviderStreams> {
    let stream_inner = Arc::clone(&inner);
    let stream: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let resolved = resolve_cloudflare_model(model, composed.env.as_ref());
            (stream_inner.stream)(&resolved, transcript, composed)
        },
    );
    let simple: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let resolved = resolve_cloudflare_model(model, composed.env.as_ref());
            (inner.stream_simple)(&resolved, transcript, composed)
        },
    );
    Arc::new(ProviderStreams {
        stream,
        stream_simple: simple,
    })
}

/// `resolveCloudflareModel`: the model's base URL with `{CLOUDFLARE_ACCOUNT_ID}` and
/// `{CLOUDFLARE_GATEWAY_ID}` replaced from the resolved provider env.
///
/// A placeholder with no value stays a placeholder, which is the original's `?? {NAME}` fallback.
fn resolve_cloudflare_model(model: &Model, env: Option<&ProviderEnv>) -> Model {
    let Some(env) = env else {
        return model.clone();
    };
    let mut base_url = model.base_url.clone();
    for (name, placeholder) in [
        ("CLOUDFLARE_ACCOUNT_ID", "{CLOUDFLARE_ACCOUNT_ID}"),
        ("CLOUDFLARE_GATEWAY_ID", "{CLOUDFLARE_GATEWAY_ID}"),
    ] {
        if let Some(value) = env.get(name) {
            base_url = base_url.replace(placeholder, value);
        }
    }
    if base_url == model.base_url {
        return model.clone();
    }
    let mut resolved = model.clone();
    resolved.base_url = base_url;
    resolved
}

/// Deserialise the composed options into an adapter's own type.
fn options_of<T: serde::de::DeserializeOwned>(
    composed: &ComposedRequest,
) -> Result<Option<T>, String> {
    let Some(object) = composed.provider_options.as_ref() else {
        return Ok(None);
    };
    let text = dpi_ai_core::json::JsonValue::Object(object.clone()).to_json_text();
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| format!("provider options do not fit this api: {error}"))
}

/// The adapter takes a `Context`; the facade hands a normalised `TranscriptContext`.
fn context_of(transcript: &TranscriptContext) -> dpi_ai_core::context::Context {
    dpi_ai_core::context::Context {
        system_prompt: None,
        messages: transcript.messages.clone(),
        tools: None,
        extra: dpi_ai_core::Extra::new(),
    }
}

/// A stream that fails terminally, for a request this bridge cannot build.
fn failing(message: String, model: &Model) -> AssistantMessageEventStream {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn transport() -> BuiltinTransport {
        BuiltinTransport::new(Arc::new(crate::http::NoHttpClient))
    }

    fn classifier_model(provider: &str, api: &str) -> ClassifierModel {
        let text = format!(
            r#"{{"type":"classifier","id":"m","name":"m","api":"{api}",
                "provider":"{provider}",
                "baseUrl":"https://x/{{CLOUDFLARE_ACCOUNT_ID}}/{{CLOUDFLARE_GATEWAY_ID}}",
                "input":["text"],
                "cost":{{"input":1,"output":1,"cacheRead":0,"cacheWrite":0}},
                "contextWindow":8000}}"#
        );
        serde_json::from_str(&text).expect("classifier model parses")
    }

    /// The per-provider classifier maps: the api each provider serves, and no others.
    #[test]
    fn each_provider_composes_the_classifier_apis_the_original_does() {
        let transport = transport();
        let cases = [
            ("openai", vec!["openai-decisions"]),
            (
                "github-copilot",
                vec!["openai-decisions", "typesafe-system-one"],
            ),
            ("opencode", vec!["typesafe-system-one"]),
            ("openrouter", vec!["typesafe-system-one"]),
            ("typesafe", vec!["typesafe-system-one"]),
            (
                "cloudflare-workers-ai",
                vec!["cloudflare-workers-ai-system-one"],
            ),
            ("radius", vec!["pi-decision"]),
        ];
        for (provider_id, apis) in cases {
            let provider = builtin_provider(provider_id, &transport)
                .unwrap_or_else(|| panic!("{provider_id} builds"));
            for api in &apis {
                let model = classifier_model(provider_id, api);
                assert!(
                    provider.classifiers.for_model(&model).is_some(),
                    "{provider_id} reaches {api}"
                );
            }
            assert_eq!(
                provider.classifiers.len(),
                apis.len(),
                "{provider_id} composes exactly its own classifier apis"
            );
        }
        // A provider with no classifiers member at all.
        let anthropic = builtin_provider("anthropic", &transport).expect("anthropic builds");
        assert!(anthropic.classifiers.is_empty());
    }

    /// `copilotV1`: the classifier's base URL gains exactly one `/v1`, trailing slashes removed.
    #[test]
    fn copilot_v1_appends_the_version_prefix() {
        let seen = Arc::new(Mutex::new(None::<String>));
        let recorder = Arc::clone(&seen);
        let inner: ClassifyMember = Arc::new(move |model, _, _| {
            *recorder.lock().expect("not poisoned") = Some(model.base_url.clone());
            Box::pin(async {
                panic!("the wrapper is the whole test; the inner call is not expected to run")
            })
        });
        let wrapped = copilot_v1(inner);
        let model = classifier_model("github-copilot", "openai-decisions");
        let context = dpi_ai_core::ClassifierContext {
            state: dpi_ai_core::json::JsonObject::new(),
            images: None,
            questions: dpi_ai_core::json::OrderedMap::new(),
            extra: Default::default(),
        };
        std::mem::drop(wrapped(&model, &context, None));
        assert_eq!(
            seen.lock().expect("not poisoned").clone(),
            Some(format!("{}/v1", model.base_url.trim_end_matches('/')))
        );
    }

    fn chat_model(provider: &str, id: &str) -> AnyModel {
        let text = format!(
            r#"{{"id":"{id}","name":"{id}","api":"openai-completions","provider":"{provider}",
                "baseUrl":"https://x/v1","input":["text"],"reasoning":false,
                "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
                "contextWindow":8000,"maxTokens":1000}}"#
        );
        AnyModel::Chat(serde_json::from_str(&text).expect("chat model parses"))
    }

    fn classifier_any(provider: &str, id: &str) -> AnyModel {
        let mut model = classifier_model(provider, "openai-decisions");
        model.id = id.to_string();
        AnyModel::Classifier(model)
    }

    /// An OAuth credential carrying the login's recorded id lists.
    fn oauth_credential(lists: &[(&str, &[&str])]) -> crate::auth::Credential {
        let mut extra = dpi_ai_core::Extra::new();
        for (key, ids) in lists {
            let values: Vec<dpi_ai_core::json::JsonValue> = ids
                .iter()
                .map(|id| dpi_ai_core::json::JsonValue::from(*id))
                .collect();
            extra.insert(
                (*key).to_string(),
                dpi_ai_core::json::JsonValue::Array(values),
            );
        }
        crate::auth::Credential::OAuth {
            refresh: "refresh".to_string(),
            access: "access".to_string(),
            expires: dpi_ai_core::JsNumber::new(0.0),
            extra,
        }
    }

    fn ids(models: &[AnyModel]) -> Vec<String> {
        models.iter().map(|model| model.id().to_string()).collect()
    }

    /// openai: a ChatGPT token must not see the Decisions classifier models; an api key may.
    #[test]
    fn the_openai_oauth_filter_hides_classifier_models() {
        let models = vec![chat_model("openai", "gpt"), classifier_any("openai", "dec")];
        let filter_all = filters_for(provider_spec("openai").expect("spec"))
            .filter_all
            .expect("filter_all");
        assert_eq!(ids(&filter_all(&models, true, None)), vec!["gpt", "dec"]);
        let oauth = oauth_credential(&[]);
        assert_eq!(
            ids(&filter_all(&models, true, Some(&oauth))),
            vec!["gpt"],
            "the OAuth token sees only chat models"
        );
    }

    /// github-copilot: the account's recorded chat ids narrow the list, the classifier ids are
    /// separate, and a credential without a list keeps everything.
    #[test]
    fn the_copilot_filter_uses_the_accounts_allow_list() {
        let models = vec![
            chat_model("github-copilot", "a"),
            chat_model("github-copilot", "b"),
            classifier_any("github-copilot", "c"),
            classifier_any("github-copilot", "d"),
        ];
        let filters = filters_for(provider_spec("github-copilot").expect("spec"));
        let filter = filters.filter.expect("filter");
        let filter_all = filters.filter_all.expect("filter_all");
        let oauth = oauth_credential(&[
            ("availableModelIds", &["a"]),
            ("availableClassifierModelIds", &["c"]),
        ]);
        assert_eq!(ids(&filter(&models, true, Some(&oauth))), vec!["a"]);
        assert_eq!(
            ids(&filter_all(&models, true, Some(&oauth))),
            vec!["a", "c"],
            "chat and classifier allow-lists are applied separately"
        );
        // No recorded list: unchanged, which is what an api-key credential sees.
        assert_eq!(ids(&filter(&models, true, None)), vec!["a", "b", "c", "d"]);
        assert_eq!(
            ids(&filter_all(&models, true, None)),
            vec!["a", "b", "c", "d"]
        );
    }

    /// `cloudflareClassifier`: the placeholder substitution is the stream wrapper's, same env.
    #[test]
    fn the_cloudflare_classifier_substitutes_the_account_placeholder() {
        let model = classifier_model("cloudflare-workers-ai", "cloudflare-workers-ai-system-one");
        let mut env = ProviderEnv::default();
        env.insert("CLOUDFLARE_ACCOUNT_ID", "acct".to_string());
        let resolved = resolve_cloudflare_classifier_model(&model, Some(&env));
        assert!(resolved.base_url.contains("acct"));
        assert_ne!(resolved.base_url, model.base_url);
        assert_eq!(
            resolve_cloudflare_classifier_model(&model, None).base_url,
            model.base_url
        );
    }
}
