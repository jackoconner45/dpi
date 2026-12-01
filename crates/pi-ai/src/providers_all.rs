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
// `pi-ai-core`'s `Model`, `ImageModel` and `ClassifierModel` are the same shapes, so each file
// deserialises into [`AnyModel`] and a generator bug shows up as a parse failure rather than as a
// field that silently defaulted.
//
// ## Known gaps, each a separate mechanism
//
//   * **Request-time endpoint substitution for Cloudflare** is ported for the model's base URL (the
//     account and gateway placeholders in `cloudflareStreams`), and the classifiers that use the
//     same substitution are not: `pi-ai` has no classifier dispatch yet (see
//     `pi-coding-agent/docs/REMAINING.md` 1.5).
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

use pi_ai_core::stream::AssistantMessageEventStream;
use pi_ai_core::{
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
    map.insert(
        "pi-messages".to_string(),
        pi_messages_streams(transport),
    );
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
#[must_use]
pub fn builtin_catalog(transport: &BuiltinTransport) -> crate::provider_catalog::Catalog {
    let mut catalog = crate::provider_catalog::Catalog::new();
    for provider in builtin_providers(transport) {
        catalog.set_provider(crate::provider_catalog::CatalogEntry {
            provider,
            filters: crate::provider_catalog::CatalogFilters::default(),
        });
    }
    catalog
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
    Provider::create(CreateProviderOptions {
        id: spec.id.to_string(),
        name: Some(spec.name.to_string()),
        models: get_all_builtin_models(spec.id),
        auth: auth_for(spec, transport),
        api,
        classifiers: classifiers_for(spec, transport),
    })
    .expect("a built-in provider declares at least one implementation")
}

/// `classifiers`: the classifier implementations a provider composes.
///
/// The original's `radiusProvider` is the only built-in that composes `classifiers: {"pi-decision":
/// piDecisionApi()}`, and its `stream`/`streamSimple` are the `pi-messages` api the spec already
/// names. So the map is driven by the spec's apis exactly as `api` is: a provider declaring
/// `pi-decision` classifies, and every other provider has no classifier implementation, which the
/// facade reports as `Provider <id> does not support classification`.
fn classifiers_for(
    spec: &'static ProviderSpec,
    transport: &BuiltinTransport,
) -> ClassifierImplementations {
    let mut map: OrderedMap<ClassifyMember> = OrderedMap::new();
    for api in spec.apis {
        if *api == "pi-decision" {
            map.insert(
                (*api).to_string(),
                crate::pi_decision::classify_member(crate::pi_decision::ClassifierRequest {
                    http: Arc::clone(&transport.http),
                    hooks: transport.hooks.clone(),
                    runtime: transport.runtime.clone(),
                    timestamp: 0.0,
                }),
            );
        }
    }
    if map.is_empty() {
        return ClassifierImplementations::empty();
    }
    ClassifierImplementations::by_api(map)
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
        "pi-messages" => pi_messages_streams(transport),
        _ => return None,
    };
    Some(if spec.serves_cloudflare_endpoints() {
        cloudflare_streams(streams)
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
            let options: Option<pi_ai_core::OpenAICodexResponsesOptions> =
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
fn pi_messages_streams(transport: &BuiltinTransport) -> Arc<ProviderStreams> {
    let stream_transport = (
        Arc::clone(&transport.http),
        transport.clock.clone(),
        transport.hooks.clone(),
        transport.runtime.clone(),
    );
    let simple_transport = stream_transport.clone();
    let stream: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let options: Option<pi_ai_core::PiMessagesOptions> = match options_of(&composed) {
                Ok(options) => options,
                Err(message) => return failing(message, model),
            };
            let (http, clock, hooks, runtime) = stream_transport.clone();
            let request = crate::pi_messages::PiMessagesRequest {
                http,
                clock,
                hooks,
                runtime,
            };
            crate::pi_messages::stream(model, &context_of(transcript), options.as_ref(), &request)
        },
    );
    let stream_simple: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let (http, clock, hooks, runtime) = simple_transport.clone();
            let options = crate::pi_messages::merge_simple_options(&composed.simple_options());
            let request = crate::pi_messages::PiMessagesRequest {
                http,
                clock,
                hooks,
                runtime,
            };
            crate::pi_messages::stream(model, &context_of(transcript), Some(&options), &request)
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
