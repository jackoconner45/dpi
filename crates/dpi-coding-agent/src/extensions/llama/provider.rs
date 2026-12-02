// The `llama.cpp` provider, ported from `extensions/llama/provider.ts`.
//
// llama.cpp's router publishes its models, so the provider's catalog is not configuration: it is
// whatever the server reported, filtered to the models it can actually route a request to. Every
// model is served through the openai-completions transport, and a model llama.cpp reports as a
// native decision model is served as a *classifier* instead - either through llama.cpp's own System
// One endpoint or, for a chat model used as a classifier, through next-token label probabilities.
//
// The load-bearing decisions, all of them decoded from the router's catalog:
//
//   * Which models are selectable at all: a loaded model, a sleeping one (a request wakes it), and an
//     unloaded preset only when the router autoloads on first use.
//   * The context window, in the order llama.cpp reports it: the runtime `n_ctx`, then a `--ctx-size`
//     in the model's start arguments, then the window a previous refresh cached, then the trained
//     `n_ctx_train`, then 128000.
//   * Whether a chat model reasons, which is a property of its *server*: llama.cpp exposes no thinking
//     flag, so the presence of `enable_thinking` in the loaded model's chat template is the signal.
//   * Which models are chat models: a decision-only model cannot generate text and is not listed.
//
// ## Shape, and the two places it differs
//
//   * `createLlamaProvider()` builds a provider whose `getModels`/`getAllModels` are *live*: they read
//     the closure's catalog, so `setCatalog` changes what the registry lists without re-registering.
//     The port's [`dpi_ai::provider_registry::Provider`] is a value, so [`LlamaProviderController`]
//     holds the catalog and rebuilds the `Provider` on demand ([`LlamaProviderController::provider`]).
//     A host therefore re-registers after [`LlamaProviderController::set_catalog`]; the catalog the
//     registry then lists is the same one, and the difference is when the value is read.
//   * `refreshModels`' two phases have no ported counterpart. Its *cached-context-window* logic and
//     its per-model chat-template read are here as [`cached_context_windows`] and
//     [`refresh_models`], which is the part that decides anything; `RefreshModelsContext`'s
//     `stored`/`publish` plumbing belongs to the models store, which the port has as
//     `core::models_store` and which this module does not own.
//
// ## What the request does *not* need from here
//
// `stream`/`streamSimple` delegate to dpi-ai's transport wholesale. The bytes of a request are the
// openai-completions adapter's and are recorded by `ai_openai_completions`; this module's share of
// them is the model it hands over - `baseUrl`, `maxTokens`, `thinkingLevelMap`, `compat` - and that
// model object is what `coding_agent_llama.mjs` records.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai::auth::{
    ApiKeyAuth, ApiKeyCredential, AuthCheck, AuthCheckType, AuthContext, AuthInteraction,
    AuthPrompt, AuthResult, ModelsError, ModelsErrorCode, ProviderAuth, Signal,
};
use dpi_ai::classifier_shared::ClassifierCall;
use dpi_ai::llama_cpp_classify::{self, ClassifyRequest};
use dpi_ai::openai_completions_provider::{AdapterContext, openai_completions_streams};
use dpi_ai::provider_registry::{
    ApiImplementations, CreateProviderOptions, Provider, ProviderStreams,
};
use dpi_ai::typesafe_system_one;
use dpi_ai_core::model::ClassifierModelType;
use dpi_ai_core::{
    AnyModel, Api, CancelToken, ClassifierApi, ClassifierContext, ClassifierModel,
    ClassifierResult, DpiDecisionOptions, Extra, JsNumber, JsonObject, JsonValue, Model, ModelCost,
    ModelInputModality, ProviderEnv, ProviderId, ThinkingLevelMap,
};

use crate::extensions::llama::client::{
    LlamaClient, LlamaError, LlamaFetch, LlamaModelInfo, LlamaModelStatus, LlamaServerProps,
    llama_inference_url, normalize_llama_server_url,
};

/// The provider id every llama.cpp model is keyed by.
pub const LLAMA_PROVIDER_ID: &str = "llama.cpp";

/// The router address the provider assumes when nothing configures one.
pub const DEFAULT_LLAMA_SERVER_URL: &str = "http://127.0.0.1:9931";

/// The classifier transport a model answers through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LlamaClassifierApi {
    /// llama.cpp's native System One endpoint, `/v1/systemone`.
    TypesafeSystemOne,
    /// Next-token label probabilities over `/completion`, for a chat model used as a classifier.
    LlamaCppClassify,
}

impl LlamaClassifierApi {
    /// The wire spelling, which is `ClassifierModel.api`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            LlamaClassifierApi::TypesafeSystemOne => "typesafe-system-one",
            LlamaClassifierApi::LlamaCppClassify => "llama-cpp-classify",
        }
    }
}

/// The api id every chat model declares.
const CHAT_API: &str = "openai-completions";

/// The window assumed when llama.cpp reports none at all.
const FALLBACK_CONTEXT_WINDOW: f64 = 128_000.0;

/// A credential's `LLAMA_BASE_URL`, normalized, or `None` when it has one that is not a string.
#[must_use]
pub fn credential_server_url(credential: Option<&ApiKeyCredential>) -> Option<String> {
    let value = credential?.env.as_ref()?.get("LLAMA_BASE_URL")?;
    if value.trim().is_empty() {
        return None;
    }
    normalize_llama_server_url(value).ok()
}

/// The server URL a call resolves to: the credential's, then the environment's.
pub async fn resolve_server_url(
    ctx: &dyn AuthContext,
    credential: Option<&ApiKeyCredential>,
) -> Option<String> {
    let configured = match credential_server_url(credential) {
        Some(url) => Some(url),
        None => ctx
            .env("LLAMA_BASE_URL")
            .await
            .map(|value| value.trim().to_owned()),
    }?;
    normalize_llama_server_url(&configured).ok()
}

/// Whether a catalog entry can be routed to.
#[must_use]
pub fn model_is_selectable(model: &LlamaModelInfo, router_autoload: bool) -> bool {
    match model.status.value {
        LlamaModelStatus::Loaded => true,
        // llama.cpp reports idle-slept models as `sleeping`; requests wake them automatically.
        LlamaModelStatus::Sleeping => true,
        // An unloaded preset is routable only when the router can load it on first use.
        LlamaModelStatus::Unloaded => {
            router_autoload
                && model.status.failed != Some(true)
                && model.source.as_deref() == Some("preset")
        }
        LlamaModelStatus::Loading | LlamaModelStatus::Downloading => false,
    }
}

/// Whether the router loads a preset on first use, which decides whether unloaded presets are listed.
///
/// A server that refuses `/props` is treated as not autoloading, which is the original's `catch`.
pub async fn router_autoload_enabled(
    client: &LlamaClient,
    catalog: &[LlamaModelInfo],
    cancel: Option<&CancelToken>,
) -> bool {
    let has_preset = catalog.iter().any(|model| {
        model.status.value == LlamaModelStatus::Unloaded
            && model.source.as_deref() == Some("preset")
    });
    if !has_preset {
        return false;
    }
    match client.props(None, cancel).await {
        Ok(props) => props.models_autoload == Some(true),
        Err(_) => false,
    }
}

/// The context window stated in the model's start arguments, which llama.cpp does not report as `n_ctx`
/// until the model is loaded.
#[must_use]
pub fn configured_context_window(model: &LlamaModelInfo) -> Option<f64> {
    let args = model.status.args.as_deref().unwrap_or_default();
    if args.len() < 2 {
        return None;
    }
    for index in 0..args.len() - 1 {
        let flag = args[index].as_str();
        if flag != "--ctx-size" && flag != "-c" && flag != "-ctx" {
            continue;
        }
        let window: f64 = args[index + 1].trim().parse().ok()?;
        // `Number.isSafeInteger(contextWindow) && contextWindow > 0`.
        if window.is_finite()
            && window.fract() == 0.0
            && window.abs() <= 9_007_199_254_740_991.0
            && window > 0.0
        {
            return Some(window);
        }
    }
    None
}

/// The context window a model gets, in the order llama.cpp reports it.
#[must_use]
pub fn context_window_of(model: &LlamaModelInfo, cached_context_window: Option<f64>) -> f64 {
    let runtime = model.meta.as_ref().and_then(|meta| meta.n_ctx);
    if let Some(window) = runtime.filter(|window| *window > 0.0) {
        return window;
    }
    if let Some(window) = configured_context_window(model) {
        return window;
    }
    if let Some(window) = cached_context_window.filter(|window| *window > 0.0) {
        return window;
    }
    let trained = model.meta.as_ref().and_then(|meta| meta.n_ctx_train);
    match trained.filter(|window| *window > 0.0) {
        Some(window) => window,
        None => FALLBACK_CONTEXT_WINDOW,
    }
}

/// Whether llama.cpp reports a native decision model.
///
/// Since llama.cpp 0.6.0, `GET /models` lists `decisions` in `architecture.output_modalities` for
/// these models, including unloaded and sleeping ones. Older servers report `["text"]` or omit
/// `architecture`, so their models are treated as chat models.
#[must_use]
pub fn is_decision_model(model: &LlamaModelInfo) -> bool {
    has_output_modality(model, "decisions")
}

/// Whether a model is listed for chat: a decision-only model cannot generate text.
#[must_use]
pub fn is_chat_model(model: &LlamaModelInfo) -> bool {
    !is_decision_model(model) || has_output_modality(model, "text")
}

/// Whether the model's architecture lists `modality` as an output.
fn has_output_modality(model: &LlamaModelInfo, modality: &str) -> bool {
    model
        .architecture
        .as_ref()
        .and_then(|architecture| architecture.output_modalities.as_deref())
        .is_some_and(|modalities| modalities.iter().any(|entry| entry == modality))
}

/// Whether the model's architecture lists `modality` as an input.
fn accepts_input_modality(model: &LlamaModelInfo, modality: &str) -> bool {
    model
        .architecture
        .as_ref()
        .and_then(|architecture| architecture.input_modalities.as_deref())
        .is_some_and(|modalities| modalities.iter().any(|entry| entry == modality))
}

/// The free pricing every llama.cpp model carries: the server is the user's own.
fn free_cost() -> ModelCost {
    ModelCost {
        input: JsNumber::new(0.0),
        output: JsNumber::new(0.0),
        cache_read: JsNumber::new(0.0),
        cache_write: JsNumber::new(0.0),
        tiers: None,
        extra: Extra::new(),
    }
}

/// The inputs a model accepts.
fn input_modalities(model: &LlamaModelInfo) -> Vec<ModelInputModality> {
    if accepts_input_modality(model, "image") {
        vec![ModelInputModality::Text, ModelInputModality::Image]
    } else {
        vec![ModelInputModality::Text]
    }
}

/// A llama.cpp model used as a classifier.
///
/// Decision models answer natively through llama.cpp's System One endpoint (`/v1/systemone`); chat
/// models fall back to `llama-cpp-classify`, which reads answers from next-token label probabilities
/// and takes no images. llama.cpp reads System One images from the `images` list of data URLs, not
/// from TypeSafe's `assets`, which is what `compat.imageInput` states.
#[must_use]
pub fn to_pi_classifier_model(
    model: &LlamaModelInfo,
    server_url: &str,
    cached_context_window: Option<f64>,
) -> ClassifierModel {
    let decision = is_decision_model(model);
    let image = decision && accepts_input_modality(model, "image");
    let base_url = if decision {
        llama_inference_url(server_url).unwrap_or_else(|_| server_url.to_owned())
    } else {
        server_url.to_owned()
    };
    let mut compat = JsonObject::default();
    if image {
        compat.insert("imageInput", JsonValue::String("images".to_owned()));
        compat.insert("sendImageOptInHeader", JsonValue::Bool(false));
    }
    ClassifierModel {
        model_type: ClassifierModelType::Classifier,
        id: model.id.clone(),
        name: model.id.clone(),
        api: ClassifierApi::from(if decision {
            LlamaClassifierApi::TypesafeSystemOne.as_str()
        } else {
            LlamaClassifierApi::LlamaCppClassify.as_str()
        }),
        provider: ProviderId::from(LLAMA_PROVIDER_ID),
        base_url,
        input: if image {
            vec![ModelInputModality::Text, ModelInputModality::Image]
        } else {
            vec![ModelInputModality::Text]
        },
        input_limits: None,
        cost: free_cost(),
        headers: None,
        context_window: JsNumber::new(context_window_of(model, cached_context_window)),
        compat: if image { Some(compat) } else { None },
        extra: Extra::new(),
    }
}

/// Whether a catalog entry is one of this provider's classifier models.
#[must_use]
pub fn is_llama_classifier_model(model: &AnyModel) -> bool {
    match model {
        AnyModel::Classifier(classifier) => {
            classifier.api.as_str() == LlamaClassifierApi::LlamaCppClassify.as_str()
                || classifier.api.as_str() == LlamaClassifierApi::TypesafeSystemOne.as_str()
        }
        AnyModel::Chat(_) | AnyModel::Image(_) => false,
    }
}

/// A chat model, served through the openai-completions transport.
///
/// `maxTokens` follows the context window because llama.cpp has no separate output cap, and `compat`
/// states what the router does not support: no server-side store, no reasoning-effort field, no strict
/// tool schemas, usage in the stream, and `max_tokens` as the output field.
///
/// # Errors
///
/// A server URL [`normalize_llama_server_url`] refuses.
pub fn to_pi_model(
    model: &LlamaModelInfo,
    server_url: &str,
    props: Option<&LlamaServerProps>,
    cached_context_window: Option<f64>,
) -> Result<Model, LlamaError> {
    let context_window = context_window_of(model, cached_context_window);
    let reasoning = props
        .and_then(|props| props.chat_template.as_deref())
        .is_some_and(|template| template.contains("enable_thinking"));
    let mut compat = JsonObject::default();
    compat.insert("supportsStore", JsonValue::Bool(false));
    compat.insert("supportsReasoningEffort", JsonValue::Bool(false));
    compat.insert("supportsUsageInStreaming", JsonValue::Bool(true));
    compat.insert("supportsStrictMode", JsonValue::Bool(false));
    compat.insert("maxTokensField", JsonValue::String("max_tokens".to_owned()));
    if reasoning {
        compat.insert(
            "thinkingFormat",
            JsonValue::String("qwen-chat-template".to_owned()),
        );
    }
    // Only `off` and `medium` reach the template; the rest are hidden, which is `null` in the map.
    let thinking_level_map = reasoning.then(|| ThinkingLevelMap {
        off: Some(Some("off".to_owned())),
        minimal: Some(None),
        low: Some(None),
        medium: Some(Some("medium".to_owned())),
        high: Some(None),
        xhigh: Some(None),
        max: Some(None),
        extra: Extra::new(),
    });
    Ok(Model {
        model_type: None,
        id: model.id.clone(),
        name: model.id.clone(),
        api: Api::from(CHAT_API),
        provider: ProviderId::from(LLAMA_PROVIDER_ID),
        base_url: llama_inference_url(server_url)?,
        input: input_modalities(model),
        input_limits: None,
        cost: free_cost(),
        headers: None,
        reasoning,
        thinking_level_map,
        prompt_cache: None,
        context_window: JsNumber::new(context_window),
        max_tokens: JsNumber::new(context_window),
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        compat: Some(compat),
        extra: Extra::new(),
    })
}

/// The context windows a previous refresh recorded, by model id.
///
/// The original reads them back from the stored catalog so a model whose router entry no longer
/// reports a window keeps the one it had.
#[must_use]
pub fn cached_context_windows(stored: &[AnyModel]) -> std::collections::BTreeMap<String, f64> {
    let mut windows = std::collections::BTreeMap::new();
    for model in stored {
        match model {
            AnyModel::Chat(chat) if chat.provider.as_str() == LLAMA_PROVIDER_ID => {
                windows.insert(chat.id.clone(), chat.context_window.get());
            }
            AnyModel::Classifier(classifier)
                if classifier.provider.as_str() == LLAMA_PROVIDER_ID =>
            {
                windows.insert(classifier.id.clone(), classifier.context_window.get());
            }
            _ => {}
        }
    }
    windows
}

/// The catalog a refresh produces from one `GET /models` answer.
///
/// Only a loaded model exposes its chat template without side effects: an unloaded autoload preset
/// would have to be loaded, and querying a sleeping model may wake it. Those models therefore stay
/// without thinking support until they are loaded and a later refresh discovers it. Decision models
/// need no template, and llama.cpp reports them regardless of their status, so their classifiers are
/// built for every selectable model.
pub async fn refresh_models(
    client: &LlamaClient,
    catalog: &[LlamaModelInfo],
    cached: &std::collections::BTreeMap<String, f64>,
    cancel: Option<&CancelToken>,
) -> Result<LlamaCatalog, LlamaError> {
    let router_autoload = router_autoload_enabled(client, catalog, cancel).await;
    let selectable: Vec<&LlamaModelInfo> = catalog
        .iter()
        .filter(|model| model_is_selectable(model, router_autoload))
        .collect();
    let mut models = Vec::new();
    for model in selectable.iter().filter(|model| is_chat_model(model)) {
        let window = cached.get(&model.id).copied();
        if model.status.value != LlamaModelStatus::Loaded {
            models.push(to_pi_model(model, client.server_url(), None, window)?);
            continue;
        }
        let props = client.props(Some(&model.id), cancel).await?;
        models.push(to_pi_model(
            model,
            client.server_url(),
            Some(&props),
            window,
        )?);
    }
    let classifiers = selectable
        .iter()
        .map(|model| {
            to_pi_classifier_model(model, client.server_url(), cached.get(&model.id).copied())
        })
        .collect();
    Ok(LlamaCatalog {
        models,
        classifiers,
    })
}

/// A provider catalog: the chat models and the classifiers built from one router answer.
#[derive(Clone, Debug, Default)]
pub struct LlamaCatalog {
    /// The chat models, in router order.
    pub models: Vec<Model>,
    /// The classifier models, in router order.
    pub classifiers: Vec<ClassifierModel>,
}

/// The provider and the catalog it presents, `createLlamaProvider`'s return value.
pub struct LlamaProviderController {
    catalog: Mutex<LlamaCatalog>,
    auth: ProviderAuth,
    streams: Arc<ProviderStreams>,
    adapter: Arc<AdapterContext>,
}

impl LlamaProviderController {
    /// A controller over an adapter: the request pieces dpi-ai's openai-completions transport needs.
    ///
    /// The original reaches the same pieces from its process-wide transport; a Rust library owns no
    /// HTTP client, so the caller supplies the one it wants every llama.cpp request to use.
    #[must_use]
    pub fn new(adapter: Arc<AdapterContext>) -> Self {
        let auth = ProviderAuth {
            api_key: Some(Arc::new(LlamaApiKeyAuth { fetch: None })),
            oauth: None,
        };
        Self {
            catalog: Mutex::new(LlamaCatalog::default()),
            auth,
            streams: openai_completions_streams(Arc::clone(&adapter)),
            adapter,
        }
    }

    /// Replaces the catalog from one router answer, `setCatalog`.
    ///
    /// # Errors
    ///
    /// A server URL [`normalize_llama_server_url`] refuses, which the client has already refused.
    pub fn set_catalog(
        &self,
        catalog: &[LlamaModelInfo],
        server_url: &str,
        router_autoload: bool,
    ) -> Result<(), LlamaError> {
        let selectable: Vec<&LlamaModelInfo> = catalog
            .iter()
            .filter(|model| model_is_selectable(model, router_autoload))
            .collect();
        let models = selectable
            .iter()
            .filter(|model| is_chat_model(model))
            // No chat template is read here: `setCatalog` has no client, so reasoning stays off until
            // a refresh asks the loaded models what their template does.
            .map(|model| to_pi_model(model, server_url, None, None))
            .collect::<Result<Vec<_>, _>>()?;
        let classifiers = selectable
            .iter()
            .map(|model| to_pi_classifier_model(model, server_url, None))
            .collect();
        *self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = LlamaCatalog {
            models,
            classifiers,
        };
        Ok(())
    }

    /// Replaces the catalog with a refresh's result, which carries the chat-template verdicts.
    pub fn set_refreshed_catalog(&self, catalog: LlamaCatalog) {
        *self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = catalog;
    }

    /// The catalog as it stands, `getModels`/`getAllModels` and the classifiers together.
    #[must_use]
    pub fn catalog(&self) -> LlamaCatalog {
        self.catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// The chat models, `getModels`.
    #[must_use]
    pub fn models(&self) -> Vec<Model> {
        self.catalog().models
    }

    /// Every model, `getAllModels`: the chat models, then the classifiers.
    #[must_use]
    pub fn all_models(&self) -> Vec<AnyModel> {
        let catalog = self.catalog();
        catalog
            .models
            .into_iter()
            .map(AnyModel::Chat)
            .chain(catalog.classifiers.into_iter().map(AnyModel::Classifier))
            .collect()
    }

    /// The provider as it stands, to register with a model registry.
    ///
    /// The registry holds a value, so a caller registers this again after a catalog change; see the
    /// module note.
    ///
    /// # Errors
    ///
    /// The registry's refusal, which cannot happen while the provider has an api implementation.
    pub fn provider(&self) -> Result<Provider, String> {
        Provider::create(CreateProviderOptions {
            id: LLAMA_PROVIDER_ID.to_owned(),
            name: Some("llama.cpp".to_owned()),
            models: self.all_models(),
            auth: self.auth.clone(),
            api: ApiImplementations::Single(Arc::clone(&self.streams)),
            classifiers: dpi_ai::provider_registry::ClassifierImplementations::empty(),
        })
    }

    /// The auth semantics, `provider.auth`.
    #[must_use]
    pub fn auth(&self) -> &ProviderAuth {
        &self.auth
    }

    /// Classifies through the model's own api: llama.cpp's System One endpoint for a native decision
    /// model, next-token label probabilities for a chat model used as a classifier.
    pub async fn classify(
        &self,
        model: &ClassifierModel,
        context: &ClassifierContext,
        options: Option<&DpiDecisionOptions>,
    ) -> ClassifierResult {
        let timestamp = self.adapter.clock.now_ms();
        if model.api.as_str() == LlamaClassifierApi::TypesafeSystemOne.as_str() {
            return typesafe_system_one::classify(
                model,
                context,
                options,
                &ClassifierCall {
                    http: Arc::clone(&self.adapter.http),
                    hooks: self.adapter.hooks.clone(),
                    runtime: self.adapter.runtime.clone(),
                    timestamp,
                },
            )
            .await;
        }
        llama_cpp_classify::classify(
            model,
            context,
            options,
            &ClassifyRequest {
                http: Arc::clone(&self.adapter.http),
                hooks: self.adapter.hooks.clone(),
                runtime: self.adapter.runtime.clone(),
                timestamp,
            },
        )
        .await
    }
}

/// The provider, `createLlamaProvider`.
#[must_use]
pub fn create_llama_provider(adapter: Arc<AdapterContext>) -> LlamaProviderController {
    LlamaProviderController::new(adapter)
}

/// `apiKey`: the login, check and resolve of a llama.cpp server.
///
/// There is no key to verify: the server is the user's, and the credential's job is to remember the URL
/// and, optionally, the bearer token the router was started with.
pub struct LlamaApiKeyAuth {
    /// The transport the login's validation call goes through.
    ///
    /// The original always has `fetch`. This crate owns no HTTP client (`docs/PLAN.md`), so a caller
    /// that supplies one gets the original's "prove the URL before storing it" behaviour and a caller
    /// that does not stores the URL unproven.
    pub fetch: Option<Arc<dyn LlamaFetch>>,
}

/// The env var the login's placeholder is taken from, read at the original's call site.
fn env_llama_base_url() -> Option<String> {
    std::env::var("LLAMA_BASE_URL")
        .ok()
        .filter(|value| !value.is_empty())
}

#[async_trait]
impl ApiKeyAuth for LlamaApiKeyAuth {
    fn name(&self) -> &str {
        "llama.cpp server"
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<Option<ApiKeyCredential>, ModelsError> {
        let entered_url = interaction
            .prompt(&AuthPrompt::Text {
                message: "llama.cpp server URL".to_owned(),
                placeholder: env_llama_base_url()
                    .or_else(|| Some(DEFAULT_LLAMA_SERVER_URL.to_owned())),
            })
            .await?;
        let chosen = if entered_url.trim().is_empty() {
            env_llama_base_url().unwrap_or_else(|| DEFAULT_LLAMA_SERVER_URL.to_owned())
        } else {
            entered_url.trim().to_owned()
        };
        let server_url = normalize_llama_server_url(&chosen)
            .map_err(|error| ModelsError::new(ModelsErrorCode::Auth, error.to_string()))?;
        let api_key = interaction
            .prompt(&AuthPrompt::Secret {
                message: "API key (optional)".to_owned(),
                placeholder: None,
            })
            .await?
            .trim()
            .to_owned();
        // The login proves the URL before it stores it: a router that does not answer is a typo, and
        // storing it would leave every later request failing.
        if let Some(fetch) = self.fetch.clone() {
            let client = LlamaClient::new(
                &server_url,
                (!api_key.is_empty()).then(|| api_key.clone()),
                fetch,
            )
            .map_err(|error| ModelsError::new(ModelsErrorCode::Auth, error.to_string()))?;
            client
                .list(false, None)
                .await
                .map_err(|error| ModelsError::new(ModelsErrorCode::Auth, error.to_string()))?;
        }
        let mut env = ProviderEnv::new();
        env.insert("LLAMA_BASE_URL", server_url);
        Ok(Some(ApiKeyCredential {
            key: (!api_key.is_empty()).then_some(api_key),
            env: Some(env),
            extra: Extra::new(),
        }))
    }

    async fn check(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
        signal: &Signal,
    ) -> Result<Option<AuthCheck>, ModelsError> {
        signal.check()?;
        Ok(resolve_server_url(ctx, credential)
            .await
            .map(|_| AuthCheck {
                kind: AuthCheckType::ApiKey,
                source: Some(if credential.is_some() {
                    "stored credential".to_owned()
                } else {
                    "LLAMA_BASE_URL".to_owned()
                }),
            }))
    }

    async fn resolve(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
        signal: &Signal,
    ) -> Result<Option<AuthResult>, ModelsError> {
        let Some(server_url) = resolve_server_url(ctx, credential).await else {
            return Ok(None);
        };
        signal.check()?;
        // A router started without a key still wants *a* bearer token: the openai-completions
        // transport sends one unconditionally, and llama.cpp ignores it.
        let api_key = match credential.and_then(|credential| credential.key.clone()) {
            Some(key) => key,
            None => match ctx.env("LLAMA_API_KEY").await {
                Some(key) => key,
                None => "local".to_owned(),
            },
        };
        let mut env = credential
            .and_then(|credential| credential.env.clone())
            .unwrap_or_default();
        env.insert("LLAMA_BASE_URL", server_url.clone());
        Ok(Some(AuthResult {
            auth: dpi_ai::auth::ModelAuth {
                api_key: Some(api_key),
                headers: None,
                base_url: llama_inference_url(&server_url).ok(),
                extra: Extra::new(),
            },
            env: Some(env),
            source: Some(if credential.is_some() {
                "stored credential".to_owned()
            } else {
                "LLAMA_BASE_URL".to_owned()
            }),
            extra: Extra::new(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::llama::client::{LlamaArchitecture, LlamaMeta, LlamaModelState};

    fn model(id: &str, status: LlamaModelStatus) -> LlamaModelInfo {
        LlamaModelInfo {
            id: id.to_owned(),
            aliases: None,
            status: LlamaModelState {
                value: status,
                args: None,
                failed: None,
                exit_code: None,
                progress: None,
            },
            architecture: None,
            source: None,
            meta: None,
        }
    }

    #[test]
    fn an_unloaded_preset_is_selectable_only_with_router_autoload() {
        let mut preset = model("qwen", LlamaModelStatus::Unloaded);
        preset.source = Some("preset".to_owned());
        assert!(model_is_selectable(&preset, true));
        assert!(!model_is_selectable(&preset, false));
        let mut failed = preset.clone();
        failed.status.failed = Some(true);
        assert!(!model_is_selectable(&failed, true));
        let mut other = preset;
        other.source = Some("downloaded".to_owned());
        assert!(!model_is_selectable(&other, true));
    }

    #[test]
    fn the_context_window_prefers_the_runtime_then_the_configured_arguments() {
        let mut entry = model("m", LlamaModelStatus::Loaded);
        assert_eq!(context_window_of(&entry, None), FALLBACK_CONTEXT_WINDOW);
        entry.status.args = Some(vec!["--ctx-size".to_owned(), "8192".to_owned()]);
        assert_eq!(context_window_of(&entry, Some(4096.0)), 8192.0);
        entry.meta = Some(LlamaMeta {
            n_ctx: Some(16384.0),
            ..LlamaMeta::default()
        });
        assert_eq!(context_window_of(&entry, Some(4096.0)), 16384.0);
    }

    #[test]
    fn a_non_integer_context_argument_is_ignored() {
        let mut entry = model("m", LlamaModelStatus::Loaded);
        entry.status.args = Some(vec!["-c".to_owned(), "8k".to_owned()]);
        assert_eq!(configured_context_window(&entry), None);
        entry.status.args = Some(vec!["-ctx".to_owned(), "0".to_owned()]);
        assert_eq!(configured_context_window(&entry), None);
    }

    #[test]
    fn a_decision_only_model_is_not_a_chat_model() {
        let mut entry = model("judge", LlamaModelStatus::Loaded);
        entry.architecture = Some(LlamaArchitecture {
            input_modalities: Some(vec!["text".to_owned()]),
            output_modalities: Some(vec!["decisions".to_owned()]),
        });
        assert!(is_decision_model(&entry));
        assert!(!is_chat_model(&entry));
        let classifier = to_pi_classifier_model(&entry, "http://host:9931", None);
        assert_eq!(classifier.api.as_str(), "typesafe-system-one");
        assert_eq!(classifier.base_url, "http://host:9931/v1");
    }

    #[test]
    fn an_older_server_reports_decision_models_as_chat_models() {
        let entry = model("judge", LlamaModelStatus::Loaded);
        assert!(!is_decision_model(&entry));
        assert!(is_chat_model(&entry));
        assert_eq!(
            to_pi_classifier_model(&entry, "http://host:9931", None)
                .api
                .as_str(),
            "llama-cpp-classify"
        );
    }

    #[test]
    fn thinking_comes_from_the_chat_template_and_maps_only_off_and_medium() {
        let entry = model("qwen", LlamaModelStatus::Loaded);
        let props = LlamaServerProps {
            models_autoload: None,
            chat_template: Some("{% if enable_thinking %}...{% endif %}".to_owned()),
        };
        let rendered = to_pi_model(&entry, "http://host:9931", Some(&props), None).expect("model");
        assert!(rendered.reasoning);
        let map = rendered.thinking_level_map.expect("a thinking map");
        assert_eq!(map.off, Some(Some("off".to_owned())));
        assert_eq!(map.medium, Some(Some("medium".to_owned())));
        assert_eq!(map.high, Some(None), "high is hidden");
        assert_eq!(
            rendered.max_tokens.get(),
            rendered.context_window.get(),
            "llama.cpp has no separate output cap"
        );
        assert_eq!(rendered.base_url, "http://host:9931/v1");
        assert_eq!(rendered.api.as_str(), CHAT_API);
        let compat = rendered.compat.expect("compat");
        assert_eq!(
            compat.get("thinkingFormat"),
            Some(&JsonValue::String("qwen-chat-template".to_owned()))
        );
    }

    #[test]
    fn a_model_without_the_template_has_no_thinking_map() {
        let entry = model("llama", LlamaModelStatus::Loaded);
        let rendered = to_pi_model(&entry, "http://host:9931", None, None).expect("model");
        assert!(!rendered.reasoning);
        assert_eq!(rendered.thinking_level_map, None);
        let compat = rendered.compat.expect("compat");
        assert_eq!(compat.get("thinkingFormat"), None);
        assert_eq!(
            compat.get("maxTokensField"),
            Some(&JsonValue::String("max_tokens".to_owned()))
        );
    }

    #[test]
    fn an_image_input_model_reports_both_modalities() {
        let mut entry = model("vision", LlamaModelStatus::Loaded);
        entry.architecture = Some(LlamaArchitecture {
            input_modalities: Some(vec!["text".to_owned(), "image".to_owned()]),
            output_modalities: Some(vec!["text".to_owned()]),
        });
        let rendered = to_pi_model(&entry, "http://host:9931", None, None).expect("model");
        assert_eq!(
            rendered.input,
            vec![ModelInputModality::Text, ModelInputModality::Image]
        );
    }

    #[test]
    fn a_credential_url_wins_over_the_environment() {
        let mut credential = ApiKeyCredential::default();
        let mut env = ProviderEnv::new();
        env.insert("LLAMA_BASE_URL", "http://stored:9931/".to_owned());
        credential.env = Some(env);
        assert_eq!(
            credential_server_url(Some(&credential)).as_deref(),
            Some("http://stored:9931")
        );
        assert_eq!(credential_server_url(None), None);
    }
}
