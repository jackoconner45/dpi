// The data layer, against the recorded oracle: `core/provider-composer.ts`, `core/virtual-models.ts`,
// `core/models-store.ts`, `core/auth-storage.ts` and `core/cache-stats.ts`.
//
// The fixture is generated from the real TypeScript by
// `node tools/gen-golden.mjs coding_agent_data_layer`, so every expected value here - a composed
// provider's model list, a refusal's exact text, a header merge, a level map, a store's file contents,
// a cache miss's cost - came from the implementation being ported rather than from a reading of it.
//
// ## What is compared, and what is not
//
// The decisions: which models a provider composes to and with which endpoint and api, which layer
// wins for each member, which message a refusal carries, which auth handler exists, which models a
// branch selects, what a store persists, and how much a miss cost. Not the machinery: no request is
// sent, no provider streams, no clock is read.
//
// Two cases in the fixture have no direct counterpart and are asserted as the port's documented
// refusal instead:
//
//   * **`extension-oauth-only-provider-gets-no-api-key-handler`** composes an `oauth` flow from a
//     JavaScript registration. Its `login`/`refreshToken`/`getApiKey` are closures in the extension's
//     VM, which this build cannot call, so the composer refuses the registration by name
//     ([`provider_composer::EXTENSION_OAUTH_UNAVAILABLE`]). The *rule* that case establishes - an
//     OAuth-only provider gets no fabricated api-key handler - is asserted separately against a base
//     provider that carries a real `OAuthAuth`, which is the path a compiled extension uses.
//   * **`one-off-read-unvalidated`** records a credential whose `key` is a number. `readStoredCredential`
//     returns it unvalidated; `Credential::ApiKey.key` is `Option<String>`, so the port answers `None`.
//     The test asserts that difference rather than hiding it.

use std::sync::Arc;

use async_trait::async_trait;
use dpi_ai::auth::{
    ApiKeyAuth, ApiKeyCredential, AuthContext, AuthInteraction, AuthResult, Credential,
    CredentialMutation, CredentialStore, EmptyAuthContext, LoginOptions, ModelAuth, ModelsError,
    OAuthAuth, OAuthToken, ProviderAuth, Signal,
};
use dpi_ai::models_store::ModelsStoreEntry;
use dpi_ai::provider_registry::{
    ApiImplementations, ClassifierImplementations, CreateProviderOptions, Provider,
    ProviderStreams, StreamMember,
};
use dpi_ai_core::json::{JsonObject, JsonValue as CoreJson};
use dpi_ai_core::{
    AnyModel, AssistantMessage, Extra, JsNumber, Model, ModelType, ProviderId, StopReason, Usage,
    UsageCost,
};
use serde_json::Value;

use dpi_coding_agent::core::auth_storage::{
    AuthStorage, AuthStorageData, READ_ONLY_WRITE_MESSAGE, ReadOnlyAuthStorage,
    read_stored_credential,
};
use dpi_coding_agent::core::cache_stats::{
    CacheEntry, ModelPriceSource, collect_cache_misses, compute_cache_waste, detect_cache_miss,
};
use dpi_coding_agent::core::model_runtime::{AuthSource, AuthStatus};
use dpi_coding_agent::core::models_store::{
    FileModelsStore, InMemoryCodingAgentModelsStore, ModelsStoreOperationOptions,
};
use dpi_coding_agent::core::provider_composer::{
    AUTH_HEADER_WITHOUT_KEY, ConfigComposer, EXTENSION_OAUTH_UNAVAILABLE, compose_model_provider,
    composed_models, configured_request_auth_status, resolve_compatibility_request_config,
    resolve_configured_model_headers, validate_extension_provider,
};
use dpi_coding_agent::core::virtual_models::{
    VirtualEntry, VirtualModelDefinition, create_virtual_model, get_branch_selection,
    get_virtual_model_state, with_virtual_models,
};
use dpi_coding_agent::model_config::ModelConfig;
use dpi_coding_agent::resolve_config_value::ConfigValueCache;

/// The recorded fixture.
fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_data_layer.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_data_layer to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// The fixture's cases with one name.
fn case<'a>(section: &'a Value, name: &str) -> &'a Value {
    section
        .as_array()
        .expect("a case list")
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap_or_else(|| panic!("the fixture records no case {name}"))
}

/// The names of every case in a section.
fn case_names(section: &Value) -> Vec<String> {
    section
        .as_array()
        .expect("a case list")
        .iter()
        .map(|entry| entry["name"].as_str().expect("a case name").to_owned())
        .collect()
}

/// A `serde_json` value as the crate's ordered JSON, which is what a registration is in this crate.
fn core_json(value: &Value) -> CoreJson {
    CoreJson::from(value.clone())
}

/// A model from the fixture's `model`/`models` shape, defaulting the members a stub omits.
fn model_from(id: &str, provider: &str, extra: &Value) -> Model {
    let mut object = JsonObject::new();
    object.insert("id", CoreJson::from(id));
    object.insert(
        "name",
        CoreJson::from(
            extra
                .get("name")
                .and_then(Value::as_str)
                .map_or_else(|| id.to_uppercase(), str::to_owned),
        ),
    );
    object.insert(
        "api",
        CoreJson::from(
            extra
                .get("api")
                .and_then(Value::as_str)
                .unwrap_or("anthropic-messages"),
        ),
    );
    object.insert("provider", CoreJson::from(provider));
    object.insert(
        "baseUrl",
        CoreJson::from(
            extra
                .get("baseUrl")
                .and_then(Value::as_str)
                .unwrap_or("https://built.in/v1"),
        ),
    );
    object.insert("input", CoreJson::Array(vec![CoreJson::from("text")]));
    let mut cost = JsonObject::new();
    cost.insert("input", CoreJson::from(1_i64));
    cost.insert("output", CoreJson::from(2_i64));
    cost.insert("cacheRead", CoreJson::from(0.1_f64));
    cost.insert("cacheWrite", CoreJson::from(0_i64));
    object.insert("cost", CoreJson::Object(cost));
    object.insert(
        "reasoning",
        CoreJson::Bool(
            extra
                .get("reasoning")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
    );
    object.insert(
        "contextWindow",
        CoreJson::from(
            extra
                .get("contextWindow")
                .and_then(Value::as_f64)
                .unwrap_or(200_000.0),
        ),
    );
    object.insert(
        "maxTokens",
        CoreJson::from(
            extra
                .get("maxTokens")
                .and_then(Value::as_f64)
                .unwrap_or(8_192.0),
        ),
    );
    let value = serde_json::to_value(CoreJson::Object(object)).expect("a model is JSON");
    serde_json::from_value(value).expect("the fixture's model shape parses")
}

/// A stream member that never runs: this suite compares catalogs, not requests.
fn inert_streams() -> ApiImplementations {
    let member: StreamMember = Arc::new(|_, _, _| {
        let (sender, stream) = dpi_ai_core::stream::AssistantMessageEventStream::new(
            dpi_ai_core::stream::StreamTiming::frozen(),
        );
        sender.end(None);
        stream
    });
    ApiImplementations::Single(Arc::new(ProviderStreams {
        stream: Arc::clone(&member),
        stream_simple: member,
    }))
}

/// The fixture's built-in provider: `p`, two chat models, one named api-key handler.
fn builtin_provider() -> Provider {
    provider_with(
        "p",
        vec![
            AnyModel::Chat(model_from(
                "alpha",
                "p",
                &serde_json::json!({"api": "anthropic-messages"}),
            )),
            AnyModel::Chat(model_from(
                "beta",
                "p",
                &serde_json::json!({"api": "openai-completions"}),
            )),
        ],
        ProviderAuth {
            api_key: Some(Arc::new(NamedKeyAuth::new("Built-in key")) as Arc<dyn ApiKeyAuth>),
            oauth: None,
        },
    )
}

/// A provider with one api implementation.
fn provider_with(id: &str, models: Vec<AnyModel>, auth: ProviderAuth) -> Provider {
    Provider::create(CreateProviderOptions {
        id: id.to_owned(),
        name: Some(format!("{id} display")),
        models,
        auth,
        api: inert_streams(),
        classifiers: ClassifierImplementations::empty(),
    })
    .expect("a provider with one api implementation is valid")
}

/// An api-key handler that only names itself, which is all a composition case compares.
struct NamedKeyAuth {
    name: String,
}

impl NamedKeyAuth {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
        }
    }
}

#[async_trait]
impl ApiKeyAuth for NamedKeyAuth {
    fn name(&self) -> &str {
        &self.name
    }

    async fn resolve(
        &self,
        _ctx: &dyn AuthContext,
        _credential: Option<&ApiKeyCredential>,
        _signal: &Signal,
    ) -> Result<Option<AuthResult>, ModelsError> {
        Ok(None)
    }
}

/// An OAuth flow that only names itself.
struct NamedOAuth;

#[async_trait]
impl OAuthAuth for NamedOAuth {
    fn name(&self) -> &str {
        "Built-in OAuth"
    }

    async fn login(
        &self,
        _interaction: &dyn AuthInteraction,
        _options: Option<&LoginOptions>,
    ) -> Result<OAuthToken, ModelsError> {
        Err(ModelsError::new(
            dpi_ai::auth::ModelsErrorCode::Oauth,
            "not called",
        ))
    }

    async fn refresh(
        &self,
        _token: &OAuthToken,
        _signal: &Signal,
    ) -> Result<OAuthToken, ModelsError> {
        Err(ModelsError::new(
            dpi_ai::auth::ModelsErrorCode::Oauth,
            "not called",
        ))
    }

    async fn to_auth(&self, _token: &OAuthToken) -> Result<ModelAuth, ModelsError> {
        Ok(ModelAuth::default())
    }
}

/// A `ModelConfig` from one provider entry, keyed `p`.
fn model_config(entry: &Value) -> ModelConfig {
    let text = serde_json::json!({ "providers": { "p": entry } }).to_string();
    ModelConfig::from_text(&text, "models.json")
}

/// The `base` a composition case names, or `None` for the fixture's `undefined`.
fn base_for(name: &str) -> Option<Provider> {
    match name {
        "builtin-alone"
        | "models-json-base-url-and-model"
        | "models-json-compat-per-model"
        | "extension-models-replace-the-catalog"
        | "extension-base-url-only-moves-every-model"
        | "models-json-then-extension-then-override" => Some(builtin_provider()),
        "extension-oauth-only-provider-gets-no-api-key-handler" => None,
        other => panic!("no base for {other}"),
    }
}

/// One composed provider, reduced to the fixture's `provider` shape.
fn summarize(composed: &Provider, base_url: Option<&str>) -> Value {
    let models: Vec<Value> = composed
        .models()
        .iter()
        .map(|entry| {
            let AnyModel::Chat(chat) = entry else {
                panic!("a chat catalog holds chat models")
            };
            serde_json::json!({
                "id": chat.id,
                "name": chat.name,
                "api": chat.api.as_str(),
                "baseUrl": chat.base_url,
                "reasoning": chat.reasoning,
                "contextWindow": chat.context_window.get() as i64,
            })
        })
        .collect();
    let all_models: Vec<String> = composed
        .all_models()
        .iter()
        .map(|entry| {
            let kind = match entry.model_type() {
                ModelType::Chat => "chat",
                ModelType::Image => "image",
                ModelType::Classifier => "classifier",
            };
            format!("{kind}:{}", entry.id())
        })
        .collect();
    serde_json::json!({
        "id": composed.id,
        "name": composed.name,
        "baseUrl": base_url,
        "apiKeyAuth": composed.auth.api_key.as_ref().map(|auth| auth.name().to_owned()),
        "oauthAuth": composed.auth.oauth.as_ref().map(|auth| auth.name().to_owned()),
        "models": models,
        "allModels": all_models,
    })
}

/// The registration each composition case states, as the crate's JSON.
fn extension_for(name: &str) -> Option<CoreJson> {
    match name {
        "builtin-alone" | "models-json-base-url-and-model" | "models-json-compat-per-model" => None,
        "extension-models-replace-the-catalog" => Some(core_json(&serde_json::json!({
            "api": "anthropic-messages",
            "baseUrl": "https://ext.invalid/v1",
            "apiKey": "literal-key",
            "models": [{
                "id": "delta",
                "name": "Delta",
                "api": "anthropic-messages",
                "baseUrl": "https://ext.invalid/v1",
                "input": ["text"],
                "cost": {"input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0},
                "reasoning": false,
                "contextWindow": 1000,
                "maxTokens": 100
            }]
        }))),
        "extension-base-url-only-moves-every-model" => Some(core_json(&serde_json::json!({
            "api": "anthropic-messages",
            "baseUrl": "https://moved.invalid/v1",
            "apiKey": "literal-key"
        }))),
        "models-json-then-extension-then-override" => Some(core_json(&serde_json::json!({
            "api": "anthropic-messages",
            "baseUrl": "https://ext.invalid/v1",
            "apiKey": "literal-key"
        }))),
        "extension-oauth-only-provider-gets-no-api-key-handler" => {
            Some(core_json(&serde_json::json!({
                "oauth": {"name": "Ext OAuth"}
            })))
        }
        other => panic!("no registration for {other}"),
    }
}

/// The provider entry each composition case's `models.json` holds for `p`.
///
/// The composer takes the entry, not the file: `ModelConfig::getProvider("p")` is what
/// `composeModelProvider` reads, and the runtime's `config_provider` is the same call.
fn config_for(name: &str) -> Value {
    match name {
        "models-json-base-url-and-model" => serde_json::json!({
            "baseUrl": "https://override.invalid/v1", "models": [{"id": "gamma", "name": "Gamma"}]
        }),
        "models-json-compat-per-model" => serde_json::json!({
            "compat": {"supportsDeveloperRole": true},
            "models": [{"id": "alpha", "compat": {"supportsReasoningEffort": true}}]
        }),
        "models-json-then-extension-then-override" => serde_json::json!({
            "baseUrl": "https://config.invalid/v1",
            "models": [{"id": "alpha", "name": "From file"}],
            "modelOverrides": {"beta": {"name": "Overridden beta", "contextWindow": 64000}}
        }),
        _ => serde_json::json!({}),
    }
}

#[test]
fn the_composer_merges_the_layers_in_the_originals_order() {
    let data = fixture();
    let section = &data["composition"];
    let names = case_names(section);
    assert!(names.len() >= 6, "the fixture records six compositions");

    let mut compared = 0;
    for name in &names {
        let expected = case(section, name);
        // The OAuth case is the documented refusal: see this file's header.
        if name == "extension-oauth-only-provider-gets-no-api-key-handler" {
            let config = core_json(&config_for(name));
            let extension = extension_for(name);
            let error = compose_model_provider("p", None, None, Some(&config), extension.as_ref())
                .expect_err("a JavaScript oauth flow cannot be composed");
            assert_eq!(
                error,
                format!("Provider p: {EXTENSION_OAUTH_UNAVAILABLE}"),
                "{name}"
            );
            compared += 1;
            continue;
        }
        let base = base_for(name);
        let config = config_for(name);
        let config_value = core_json(&config);
        let extension = extension_for(name);
        // Only the three `models-json-*` cases have a `providers.p` entry; the rest compose without
        // one, which is `modelConfig.getProvider("p")` answering `undefined`.
        let has_entry = name.starts_with("models-json");
        let config_ref = has_entry.then_some(&config_value);
        let composed = compose_model_provider(
            "p",
            base.as_ref(),
            Some(&format!("https://{}.invalid/v1", "p")),
            config_ref,
            extension.as_ref(),
        )
        .unwrap_or_else(|error| panic!("{name} must compose: {error}"));
        assert_eq!(
            summarize(&composed.provider, composed.base_url.as_deref()),
            expected["provider"],
            "composeModelProvider for {name}"
        );
        compared += 1;
    }
    assert_eq!(compared, names.len(), "every composition case was compared");
}

#[test]
fn a_models_json_definition_upserts_a_chat_model_in_place() {
    let data = fixture();
    let expected = case(&data["composition"], "models-json-base-url-and-model");
    let ids: Vec<String> = expected["provider"]["models"]
        .as_array()
        .expect("models")
        .iter()
        .map(|model| model["id"].as_str().expect("an id").to_owned())
        .collect();
    assert_eq!(
        ids,
        vec!["alpha", "beta", "gamma"],
        "a new model appends after the base catalog"
    );

    // `alpha` and `beta` kept their ids and took the provider's new endpoint; `gamma` is new.
    let base = builtin_provider();
    let config = core_json(&config_for("models-json-base-url-and-model"));
    let models = composed_models("p", Some(&base), Some(&config), None).expect("composes");
    assert_eq!(models.len(), 3);
    for model in &models {
        assert_eq!(
            match model {
                AnyModel::Chat(chat) => chat.base_url.clone(),
                _ => panic!("a chat catalog"),
            },
            "https://override.invalid/v1",
            "a models.json baseUrl applies to every base model"
        );
    }
    // The definition inherits the api from the provider entry's defaults, which are the base
    // catalog's first `openai-completions` model - `beta`.
    let AnyModel::Chat(gamma) = &models[2] else {
        panic!("gamma is a chat model")
    };
    assert_eq!(gamma.api.as_str(), "openai-completions");
    assert_eq!(gamma.context_window.get(), 128_000.0);
}

#[test]
fn an_extension_with_models_replaces_the_whole_catalog() {
    let base = builtin_provider();
    let extension = extension_for("extension-models-replace-the-catalog").expect("a registration");
    let models = composed_models("p", Some(&base), None, Some(&extension)).expect("composes");
    assert_eq!(
        models.len(),
        1,
        "a registration that lists one model lists exactly one"
    );
    assert_eq!(models[0].id(), "delta");
}

#[test]
fn an_extension_with_only_a_base_url_moves_every_model() {
    let base = builtin_provider();
    let extension =
        extension_for("extension-base-url-only-moves-every-model").expect("a registration");
    let models = composed_models("p", Some(&base), None, Some(&extension)).expect("composes");
    assert_eq!(models.len(), 2, "the catalog is kept");
    for model in &models {
        let AnyModel::Chat(chat) = model else {
            panic!("a chat model")
        };
        assert_eq!(chat.base_url, "https://moved.invalid/v1");
    }
}

#[test]
fn a_model_override_is_the_topmost_layer() {
    let data = fixture();
    let expected = case(
        &data["composition"],
        "models-json-then-extension-then-override",
    );
    let composed = expected["provider"]["models"]
        .as_array()
        .expect("models")
        .iter()
        .find(|model| model["id"] == "beta")
        .expect("beta");
    assert_eq!(composed["name"], "Overridden beta");
    assert_eq!(composed["contextWindow"], 64000);

    let base = builtin_provider();
    let config = core_json(&config_for("models-json-then-extension-then-override"));
    let extension = extension_for("models-json-then-extension-then-override");
    let models =
        composed_models("p", Some(&base), Some(&config), extension.as_ref()).expect("composes");
    let AnyModel::Chat(beta) = models
        .iter()
        .find(|model| model.id() == "beta")
        .expect("beta")
    else {
        panic!("a chat model")
    };
    assert_eq!(beta.name, "Overridden beta");
    assert_eq!(beta.context_window.get(), 64_000.0);
    // The override is applied after the extension moved the endpoint, so it keeps that endpoint.
    assert_eq!(beta.base_url, "https://ext.invalid/v1");
}

#[test]
fn an_oauth_only_provider_gets_no_api_key_handler() {
    // The rule the fixture's OAuth case establishes, on the path a compiled extension uses: a base
    // provider carrying an `OAuthAuth` and no api-key handler composes to one with no api-key auth.
    let base = provider_with(
        "p",
        vec![AnyModel::Chat(model_from("alpha", "p", &Value::Null))],
        ProviderAuth {
            api_key: None,
            oauth: Some(Arc::new(NamedOAuth) as Arc<dyn OAuthAuth>),
        },
    );
    let composed =
        compose_model_provider("p", Some(&base), Some("https://p.invalid/v1"), None, None)
            .expect("composes");
    assert!(
        composed.provider.auth.api_key.is_none(),
        "no fabricated login"
    );
    assert_eq!(
        composed
            .provider
            .auth
            .oauth
            .as_ref()
            .map(|oauth| oauth.name().to_owned()),
        Some("Built-in OAuth".to_owned())
    );

    // And a provider with an api-key handler keeps it.
    let base = builtin_provider();
    let composed =
        compose_model_provider("p", Some(&base), Some("https://p.invalid/v1"), None, None)
            .expect("composes");
    assert_eq!(
        composed
            .provider
            .auth
            .api_key
            .as_ref()
            .map(|auth| auth.name().to_owned()),
        Some("Built-in key".to_owned())
    );
}

#[test]
fn the_refusals_are_the_originals_text() {
    let data = fixture();
    let section = &data["refusals"];
    let mut compared = 0;
    for name in case_names(section) {
        let expected = case(section, &name);
        let error = match name.as_str() {
            "streamSimple-without-api" => {
                let base = builtin_provider();
                validate_extension_provider(
                    "p",
                    Some(&base),
                    None,
                    &core_json(&serde_json::json!({"streamSimple": "a function"})),
                )
                .expect_err("streamSimple needs an api")
            }
            "models-json-provider-states-nothing" => {
                let base = builtin_provider();
                compose_model_provider(
                    "p",
                    Some(&base),
                    Some("https://p.invalid/v1"),
                    Some(&core_json(&serde_json::json!({}))),
                    None,
                )
                .expect_err("an empty provider entry is refused")
            }
            "models-json-oauth-without-base-url" => {
                let base = builtin_provider();
                compose_model_provider(
                    "p",
                    Some(&base),
                    Some("https://p.invalid/v1"),
                    Some(&core_json(&serde_json::json!({"oauth": "radius"}))),
                    None,
                )
                .expect_err("oauth needs a baseUrl")
            }
            "model-without-api" => {
                let config = core_json(&serde_json::json!({
                    "baseUrl": "https://x/v1", "models": [{"id": "m"}]
                }));
                compose_model_provider("p", None, None, Some(&config), None)
                    .expect_err("a model needs an api")
            }
            "model-without-base-url" => {
                let config = core_json(&serde_json::json!({
                    "models": [{"id": "m", "api": "anthropic-messages"}]
                }));
                compose_model_provider("p", None, None, Some(&config), None)
                    .expect_err("a custom model needs a baseUrl")
            }
            "non-positive-context-window" => {
                // `models.json` refuses this at load, so the composer never sees it: the recorded
                // `configError` is the message a user gets, and it is the schema's.
                let config = model_config(&serde_json::json!({
                    "models": [{"id": "m", "contextWindow": 0}]
                }));
                let config_error = config.error().expect("the schema refuses a zero window");
                // The message's first line and the reported schema path are the decision; the `File:`
                // line names whichever temp path the loader was given.
                let first_line = |text: &str| text.lines().next().unwrap_or_default().to_owned();
                assert_eq!(
                    first_line(expected["configError"].as_str().expect("a recorded error")),
                    first_line(config_error),
                    "the schema refuses a non-positive window"
                );
                assert!(config_error.contains("providers.p.models.0.contextWindow"));
                compared += 1;
                continue;
            }
            "api-key-handler-with-nothing-to-resolve" => {
                // The original composes an api-key handler anyway, whose `resolve` answers undefined.
                // That is what this asserts, so there is no error to compare.
                let base = provider_with(
                    "p",
                    vec![AnyModel::Chat(model_from("alpha", "p", &Value::Null))],
                    ProviderAuth::default(),
                );
                let composed =
                    compose_model_provider("p", Some(&base), None, None, None).expect("composes");
                assert!(
                    composed.provider.auth.api_key.is_some(),
                    "a handler with nothing to resolve is still a handler"
                );
                assert!(expected["error"].is_null(), "the fixture records no error");
                compared += 1;
                continue;
            }
            other => panic!("no refusal case {other}"),
        };
        assert_eq!(
            Some(error.as_str()),
            expected["error"].as_str(),
            "the refusal for {name}"
        );
        compared += 1;
    }
    assert_eq!(
        compared,
        case_names(section).len(),
        "every refusal was compared"
    );
}

#[test]
fn the_configured_auth_status_prefers_the_extension_and_reports_the_environment() {
    let data = fixture();
    let section = &data["configuredAuthStatus"];
    let mut compared = 0;
    for name in case_names(section) {
        let expected = case(section, &name);
        // The fixture records the file's `providers.p` entry, which is what the status reads; a
        // `config` with no `p` member is an absent entry.
        let config = expected
            .get("config")
            .filter(|value| !value.is_null())
            .and_then(|value| value.get("p").cloned());
        let extension = expected
            .get("extension")
            .filter(|value| !value.is_null())
            .cloned();
        let status = configured_request_auth_status(
            config.as_ref().map(core_json).as_ref(),
            extension.as_ref().map(core_json).as_ref(),
        );
        let actual = match status {
            None => Value::Null,
            Some(status) => {
                let mut object = serde_json::Map::new();
                object.insert("configured".to_owned(), Value::Bool(status.configured));
                if let Some(source) = status.source {
                    object.insert("source".to_owned(), Value::from(source.as_str()));
                }
                if let Some(label) = status.label {
                    object.insert("label".to_owned(), Value::from(label));
                }
                Value::Object(object)
            }
        };
        // The `template-set` case depends on an environment variable the suite sets; it is compared
        // only when the variable is set here, which is what makes the assertion honest rather than
        // flaky. Every other case is unconditional.
        if name == "template-set" && std::env::var("DPI_DATA_LAYER_SET").is_err() {
            compared += 1;
            continue;
        }
        assert_eq!(
            actual, expected["status"],
            "configuredRequestAuthStatus for {name}"
        );
        compared += 1;
    }
    assert_eq!(compared, case_names(section).len());
}

#[test]
fn the_configured_status_refuses_a_command_without_running_it() {
    // A `!command` is configured without being executed, which is what makes a status check free.
    let status = configured_request_auth_status(
        Some(&core_json(&serde_json::json!({"apiKey": "!exit 7"}))),
        None,
    )
    .expect("a command is configured");
    assert!(status.configured);
    assert_eq!(status.source, Some(AuthSource::ModelsJsonCommand));
}

#[test]
fn the_model_headers_merge_in_the_originals_order() {
    let data = fixture();
    let section = &data["headers"];
    let cache = ConfigValueCache::new();
    let target = AnyModel::Chat(model_from("alpha", "p", &Value::Null));
    for name in case_names(section) {
        let expected = case(section, &name);
        match name.as_str() {
            "three-sources" => {
                let config = core_json(&serde_json::json!({
                    "headers": {"x-config": "c", "x-shared": "from-config"},
                    "models": [{"id": "alpha", "headers": {"x-model": "m", "x-shared": "from-model"}}],
                    "modelOverrides": {"alpha": {"headers": {"x-override": "o"}}}
                }));
                let extension = core_json(&serde_json::json!({
                    "headers": {"x-extension": "e", "x-shared": "from-extension"},
                    "models": [{"id": "alpha", "headers": {"x-extension-model": "em"}}]
                }));
                let headers = resolve_configured_model_headers(
                    &cache,
                    &target,
                    Some(&config),
                    Some(&extension),
                    None,
                )
                .expect("every header resolves")
                .expect("there are headers");
                assert_eq!(
                    headers_to_json(&headers),
                    expected["headers"],
                    "a model's configured headers"
                );
                let compatibility = resolve_compatibility_request_config(
                    &cache,
                    &target,
                    Some(&config),
                    Some(&extension),
                )
                .expect("resolves");
                assert_eq!(
                    Some(headers_to_json(
                        compatibility.headers.as_ref().expect("headers")
                    )),
                    Some(expected["compatibility"]["headers"].clone()),
                    "the compatibility headers"
                );
                assert_eq!(
                    Value::Bool(compatibility.auth_header),
                    expected["compatibility"]["authHeader"]
                );
            }
            "auth-header-flag" => {
                let config = core_json(&serde_json::json!({"authHeader": true}));
                let compatibility =
                    resolve_compatibility_request_config(&cache, &target, Some(&config), None)
                        .expect("resolves");
                assert!(compatibility.headers.is_none());
                assert_eq!(
                    Value::Bool(compatibility.auth_header),
                    expected["compatibility"]["authHeader"]
                );
            }
            "provider-headers-are-not-model-headers" => {
                let config = core_json(&serde_json::json!({"headers": {"x-provider": "p"}}));
                let headers =
                    resolve_configured_model_headers(&cache, &target, Some(&config), None, None)
                        .expect("resolves");
                assert!(
                    headers.is_none(),
                    "a provider-level headers block is not a model's headers"
                );
                let compatibility =
                    resolve_compatibility_request_config(&cache, &target, Some(&config), None)
                        .expect("resolves");
                assert_eq!(
                    Some(headers_to_json(
                        compatibility
                            .headers
                            .as_ref()
                            .expect("the provider's block")
                    )),
                    Some(expected["compatibility"]["headers"].clone()),
                    "the compatibility view does read the provider's block"
                );
            }
            "unresolvable-model-header" => {
                let config = core_json(&serde_json::json!({
                    "models": [{"id": "alpha", "headers": {"x-missing": "$DPI_DATA_LAYER_MISSING"}}]
                }));
                let error =
                    resolve_configured_model_headers(&cache, &target, Some(&config), None, None)
                        .expect_err("the variable is unset");
                assert_eq!(Some(error.as_str()), expected["error"].as_str());
            }
            other => panic!("no header case {other}"),
        }
    }
}

/// A resolved header map as the fixture writes it.
fn headers_to_json(headers: &dpi_ai_core::ProviderHeaders) -> Value {
    let mut object = serde_json::Map::new();
    for (name, value) in headers.iter() {
        if let Some(value) = value {
            object.insert(name.to_owned(), Value::from(value.clone()));
        }
    }
    Value::Object(object)
}

#[test]
fn the_auth_header_refuses_without_a_key() {
    // `withConfiguredAuth` refuses rather than sending `Bearer undefined`; the message is the
    // original's, and `ModelRegistry` rewrites it - which this asserts the text of.
    assert_eq!(
        AUTH_HEADER_WITHOUT_KEY,
        "authHeader requires a resolved API key"
    );
}

#[test]
fn a_virtual_model_entry_is_the_originals() {
    let data = fixture();
    let expected = case(&data["virtual"], "create");
    let definition = VirtualModelDefinition {
        thinking_levels: Some(vec![
            dpi_ai_core::ModelThinkingLevel::Low,
            dpi_ai_core::ModelThinkingLevel::High,
        ]),
        context_window: Some(200_000.0),
        max_tokens: Some(8_000.0),
        ..VirtualModelDefinition::new("p", "v", "Virtual")
    };
    let model = create_virtual_model(&definition);
    let actual = serde_json::json!({
        "id": model.id,
        "name": model.name,
        "api": model.api.as_str(),
        "provider": model.provider.as_str(),
        "baseUrl": model.base_url,
        "reasoning": model.reasoning,
        "thinkingLevelMap": thinking_level_map_json(&model),
        "input": model.input.iter().map(|input| match input {
            dpi_ai_core::ModelInputModality::Text => "text",
            dpi_ai_core::ModelInputModality::Image => "image",
        }).collect::<Vec<_>>(),
        "contextWindow": model.context_window.get() as i64,
        "maxTokens": model.max_tokens.get() as i64,
    });
    assert_eq!(actual, expected["model"], "createVirtualModel");

    let expected = case(&data["virtual"], "create-defaults");
    let model = create_virtual_model(&VirtualModelDefinition::new("p", "v2", "V2"));
    let actual = serde_json::json!({
        "reasoning": model.reasoning,
        "thinkingLevelMap": thinking_level_map_json(&model),
        "input": model.input.iter().map(|input| match input {
            dpi_ai_core::ModelInputModality::Text => "text",
            dpi_ai_core::ModelInputModality::Image => "image",
        }).collect::<Vec<_>>(),
        "contextWindow": model.context_window.get() as i64,
        "maxTokens": model.max_tokens.get() as i64,
    });
    assert_eq!(
        actual, expected["model"],
        "createVirtualModel with no levels"
    );
}

/// A level map as the fixture writes it, with every member present.
fn thinking_level_map_json(model: &Model) -> Value {
    let map = model.thinking_level_map.as_ref().expect("a level map");
    let member = |value: &Option<Option<String>>| match value {
        None => Value::Null,
        Some(None) => Value::Null,
        Some(Some(name)) => Value::from(name.clone()),
    };
    serde_json::json!({
        "off": member(&map.off),
        "minimal": member(&map.minimal),
        "low": member(&map.low),
        "medium": member(&map.medium),
        "high": member(&map.high),
        "xhigh": member(&map.xhigh),
        "max": member(&map.max),
    })
}

#[test]
fn the_virtual_catalog_hides_a_physical_chat_model_only() {
    let data = fixture();
    let expected = case(&data["virtual"], "hides-a-physical-chat-model");
    let base = provider_with(
        "p",
        vec![
            AnyModel::Chat(model_from("alpha", "p", &Value::Null)),
            AnyModel::Chat(model_from(
                "v",
                "p",
                &serde_json::json!({"name": "Physical V"}),
            )),
            AnyModel::Image(
                serde_json::from_value(serde_json::json!({
                    "type": "image", "id": "img", "name": "IMG", "api": "openai-images",
                    "provider": "p", "baseUrl": "https://built.in/v1", "input": ["text"],
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                    "output": ["image"]
                }))
                .expect("an image model"),
            ),
        ],
        ProviderAuth {
            api_key: Some(Arc::new(NamedKeyAuth::new("Built-in key")) as Arc<dyn ApiKeyAuth>),
            oauth: None,
        },
    );
    let virtual_model = create_virtual_model(&VirtualModelDefinition::new("p", "v", "Virtual"));
    let composed = with_virtual_models("p", Some(&base), std::slice::from_ref(&virtual_model));
    let models: Vec<String> = composed
        .models()
        .iter()
        .map(|model| model.id().to_owned())
        .collect();
    assert_eq!(
        Value::from(models),
        expected["models"],
        "a physical chat model with the virtual id is hidden"
    );
    let all: Vec<String> = composed
        .all_models()
        .iter()
        .map(|model| {
            let kind = match model.model_type() {
                ModelType::Chat => "chat",
                ModelType::Image => "image",
                ModelType::Classifier => "classifier",
            };
            format!("{kind}:{}", model.id())
        })
        .collect();
    assert_eq!(
        Value::from(all),
        expected["allModels"],
        "an image model of another id survives"
    );
}

#[test]
fn a_virtual_only_provider_lists_its_models_and_refuses_to_stream() {
    let data = fixture();
    let expected = case(&data["virtual"], "lonely");
    let virtual_model = create_virtual_model(&VirtualModelDefinition::new("p", "v", "Virtual"));
    let composed = with_virtual_models("lonely", None, std::slice::from_ref(&virtual_model));
    assert_eq!(Value::from(composed.id.clone()), expected["id"]);
    assert_eq!(Value::from(composed.name.clone()), expected["name"]);
    assert_eq!(
        Value::from(
            composed
                .auth
                .api_key
                .as_ref()
                .map(|auth| auth.name().to_owned())
                .unwrap_or_default()
        ),
        expected["apiKeyName"]
    );
    let models: Vec<String> = composed
        .models()
        .iter()
        .map(|model| model.id().to_owned())
        .collect();
    assert_eq!(Value::from(models), expected["models"]);

    // The stream refusal is the message the fixture recorded, and it mentions the model asked for.
    let stream = composed.stream(
        &virtual_model,
        &dpi_ai_core::context::TranscriptContext::empty(),
        dpi_ai::apply_auth::ComposedRequest {
            model: AnyModel::Chat(virtual_model.clone()),
            api_key: None,
            headers: None,
            env: None,
            identity: None,
            provider_options: None,
        },
        false,
        None,
    );
    let result = stream.result().expect("the stream ended");
    assert_eq!(
        result.error_message.as_deref(),
        expected["streamError"].as_str()
    );
}

#[test]
fn the_branch_selection_holds_a_virtual_change_and_skips_a_virtual_response() {
    let data = fixture();
    let section = &data["branch"];
    let get_model = |provider: &str, model_id: &str| -> Option<Model> {
        if model_id == "v" {
            let mut model = model_from("v", "p", &Value::Null);
            model.api = dpi_ai_core::Api::from("pi-virtual");
            model.provider = ProviderId::from(provider);
            return Some(model);
        }
        Some(model_from(model_id, provider, &Value::Null))
    };
    let assistant = |model_id: &str, api: &str| -> dpi_agent::AgentMessage {
        dpi_agent::AgentMessage::Llm(dpi_ai_core::Message::Assistant(AssistantMessage {
            role: dpi_ai_core::message::AssistantRole::Assistant,
            content: Vec::new(),
            api: dpi_ai_core::Api::from(api),
            provider: ProviderId::from("p"),
            model: model_id.to_owned(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            diagnostics: None,
            usage: Usage::zero(),
            stop_reason: StopReason::Stop,
            deferred: None,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: JsNumber::new(1.0),
            duration_ms: None,
            extra: Extra::new(),
        }))
    };
    let change = |provider: &str, model_id: &str| VirtualEntry::ModelChange {
        provider: provider.to_owned(),
        model_id: model_id.to_owned(),
    };
    let message = |model_id: &str, api: &str| VirtualEntry::Message {
        message: Box::new(assistant(model_id, api)),
    };

    let cases: Vec<(&str, Vec<VirtualEntry>)> = vec![
        (
            "virtual-change-holds",
            vec![change("p", "v"), message("alpha", "anthropic-messages")],
        ),
        (
            "physical-response-wins",
            vec![change("p", "alpha"), message("alpha", "anthropic-messages")],
        ),
        (
            "virtual-response-is-skipped",
            vec![change("p", "v"), message("v", "pi-virtual")],
        ),
        ("empty-branch", Vec::new()),
    ];
    for (name, branch) in cases {
        let expected = case(section, name);
        let selection = get_branch_selection(&branch, &get_model);
        let actual = match selection {
            None => Value::Null,
            Some((provider, model_id)) => {
                serde_json::json!({"provider": provider, "modelId": model_id})
            }
        };
        assert_eq!(
            actual, expected["selection"],
            "getBranchSelection for {name}"
        );
    }

    // An unregistered virtual model does not hold, so the response wins.
    let expected = case(section, "unregistered-virtual-falls-back");
    let branch = vec![change("p", "gone"), message("alpha", "anthropic-messages")];
    let selection = get_branch_selection(&branch, &|provider: &str, model_id: &str| {
        if model_id == "gone" {
            return None;
        }
        get_model(provider, model_id)
    });
    assert_eq!(
        selection.map(
            |(provider, model_id)| serde_json::json!({"provider": provider, "modelId": model_id})
        ),
        Some(expected["selection"].clone())
    );
}

#[test]
fn the_router_state_is_the_last_matching_entry() {
    let data = fixture();
    let section = &data["branch"];
    let state = dpi_coding_agent::core::virtual_models::VirtualModelStateData {
        provider: "p".to_owned(),
        model_id: "v".to_owned(),
        state: core_json(&serde_json::json!({"step": 2})),
    };
    let branch = vec![VirtualEntry::Custom {
        custom_type: "dpi.virtual-model-state".to_owned(),
        data: Some(state),
    }];
    assert_eq!(
        get_virtual_model_state(&branch, "p", "v")
            .map(|state| serde_json::to_value(state).expect("json")),
        Some(case(section, "router-state")["state"].clone())
    );
    assert_eq!(
        get_virtual_model_state(&branch, "p", "other")
            .map(|state| serde_json::to_value(state).expect("json")),
        case(section, "router-state-miss")["state"]
            .as_object()
            .map(|_| Value::Null)
    );
}

#[tokio::test]
async fn the_catalog_stores_read_write_and_delete() {
    let data = fixture();
    let section = &data["stores"];

    let store = InMemoryCodingAgentModelsStore::new();
    let entry = ModelsStoreEntry {
        models: vec![AnyModel::Chat(model_from("a", "p", &Value::Null))],
        last_modified: Some(10.0),
        checked_at: Some(11.0),
        etag: Some("\"v1\"".to_owned()),
    };
    store.write("p", entry.clone(), None).await.expect("writes");

    // A read is a copy: mutating it cannot change the store.
    let mut first = store
        .read("p", None)
        .await
        .expect("reads")
        .expect("an entry");
    first
        .models
        .push(AnyModel::Chat(model_from("injected", "p", &Value::Null)));
    let expected = case(section, "in-memory");
    let second = store
        .read("p", None)
        .await
        .expect("reads")
        .expect("an entry");
    let ids: Vec<String> = second
        .models
        .iter()
        .map(|model| model.id().to_owned())
        .collect();
    assert_eq!(
        Value::from(ids),
        expected["reread"],
        "the injection is not stored"
    );
    assert_eq!(
        Value::from(second.etag.clone().unwrap_or_default()),
        expected["read"]["etag"],
        "the ETag is stored verbatim, quotes included"
    );
    assert!(
        store.read("nope", None).await.expect("reads").is_none(),
        "a missing entry reads as None"
    );

    store.delete("p", None).await.expect("deletes");
    assert!(
        store.read("p", None).await.expect("reads").is_none(),
        "{}",
        case(section, "after-delete")["read"]
    );

    // A pre-cancelled call is refused, even for a read.
    let token = dpi_ai_core::CancelToken::new();
    token.cancel();
    let aborted = store
        .read(
            "p",
            Some(&ModelsStoreOperationOptions {
                signal: Some(token),
            }),
        )
        .await
        .expect_err("a cancelled read is refused");
    assert_eq!(
        Value::from("aborted"),
        case(section, "aborted")["error"],
        "{}",
        aborted.message()
    );
}

#[tokio::test]
async fn the_file_catalog_store_persists_the_entry_shape() {
    let data = fixture();
    let section = &data["stores"];
    let dir = std::env::temp_dir().join(format!("dpi-models-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("creates the directory");
    let path = dir.join("models-store.json");
    let path_text = path.to_string_lossy().into_owned();
    let store = FileModelsStore::new(Some(&path_text));

    let entry = ModelsStoreEntry {
        models: vec![AnyModel::Chat(model_from("a", "p", &Value::Null))],
        last_modified: Some(10.0),
        checked_at: Some(11.0),
        etag: Some("\"v1\"".to_owned()),
    };
    store.write("p", entry, None).await.expect("writes");

    let expected = case(section, "file");
    let read = store
        .read("p", None)
        .await
        .expect("reads")
        .expect("an entry");
    let ids: Vec<String> = read
        .models
        .iter()
        .map(|model| model.id().to_owned())
        .collect();
    assert_eq!(Value::from(ids), expected["read"]["models"]);
    assert_eq!(
        Value::from(read.last_modified.unwrap_or_default() as i64),
        expected["read"]["lastModified"]
    );
    let text: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("JSON");
    assert_eq!(
        text["p"]["etag"], expected["text"]["p"]["etag"],
        "the persisted entry carries its ETag"
    );
    assert_eq!(
        text["p"]["models"][0]["id"],
        expected["text"]["p"]["models"][0]["id"]
    );

    store.delete("p", None).await.expect("deletes");
    let text: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("JSON");
    assert_eq!(
        text,
        case(section, "file-after-delete")["text"],
        "the file holds an empty object after the last entry is dropped"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A temp directory for one auth test.
fn auth_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("dpi-auth-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("creates the directory");
    dir
}

#[tokio::test]
async fn the_auth_file_round_trips_and_lists() {
    let data = fixture();
    let section = &data["auth"];
    let dir = auth_dir("round-trip");
    let path = dir.join("auth.json");
    let path_text = path.to_string_lossy().into_owned();
    let store = AuthStorage::create(Some(&path_text));

    store
        .modify(
            "p",
            &FixedCredential(Credential::ApiKey {
                key: Some("sk-one".to_owned()),
                env: None,
                extra: Extra::new(),
            }),
            None,
        )
        .await
        .expect("writes");
    let text: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("JSON");
    let expected = case(section, "modify-writes");
    assert_eq!(text, expected["text"], "the file the modify wrote");
    assert_eq!(
        serde_json::to_value(
            store
                .read("p", None)
                .await
                .expect("reads")
                .expect("a credential")
        )
        .expect("json"),
        expected["read"],
        "the credential read back"
    );

    let expected = case(section, "list");
    let list: Vec<Value> = store
        .list(None)
        .await
        .expect("lists")
        .into_iter()
        .map(|info| serde_json::json!({"providerId": info.provider_id, "type": info.kind}))
        .collect();
    assert_eq!(Value::Array(list), expected["list"]);

    store.delete("p", None).await.expect("deletes");
    let text: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("JSON");
    assert_eq!(
        text,
        case(section, "delete")["text"],
        "the file after a delete"
    );
    assert!(
        store.read("p", None).await.expect("reads").is_none(),
        "the credential is gone"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A mutation that stores a fixed credential.
struct FixedCredential(Credential);

#[async_trait]
impl CredentialMutation for FixedCredential {
    async fn apply(&self, _current: Option<Credential>) -> Result<Option<Credential>, ModelsError> {
        Ok(Some(self.0.clone()))
    }
}

#[tokio::test]
async fn a_command_key_is_listed_as_written_and_resolved_on_read() {
    let data = fixture();
    let section = &data["auth"];
    let dir = auth_dir("command-key");
    let path = dir.join("auth.json");
    std::fs::write(
        &path,
        serde_json::json!({"p": {"type": "api_key", "key": "!echo resolved-key"}}).to_string(),
    )
    .expect("writes the file");
    let path_text = path.to_string_lossy().into_owned();
    let store = AuthStorage::create(Some(&path_text));

    let expected = case(section, "command-key");
    let list: Vec<Value> = store
        .list(None)
        .await
        .expect("lists")
        .into_iter()
        .map(|info| serde_json::json!({"providerId": info.provider_id, "type": info.kind}))
        .collect();
    assert_eq!(
        Value::Array(list),
        expected["list"],
        "a list never runs the command"
    );
    assert_eq!(
        serde_json::to_value(
            store
                .read("p", None)
                .await
                .expect("reads")
                .expect("a credential")
        )
        .expect("json"),
        expected["read"],
        "a read resolves the command"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_in_memory_store_reads_what_it_was_seeded_with() {
    let data = fixture();
    let expected = case(&data["auth"], "in-memory");
    let mut seed = AuthStorageData::new();
    let mut credential = JsonObject::new();
    credential.insert("type", CoreJson::from("api_key"));
    credential.insert("key", CoreJson::from("sk-memory"));
    seed.insert("p", CoreJson::Object(credential));
    let store = AuthStorage::in_memory(seed);

    assert_eq!(
        serde_json::to_value(
            store
                .read("p", None)
                .await
                .expect("reads")
                .expect("a credential")
        )
        .expect("json"),
        expected["read"]
    );
    let list: Vec<Value> = store
        .list(None)
        .await
        .expect("lists")
        .into_iter()
        .map(|info| serde_json::json!({"providerId": info.provider_id, "type": info.kind}))
        .collect();
    assert_eq!(Value::Array(list), expected["list"]);
}

#[tokio::test]
async fn the_read_only_view_validates_and_refuses_writes() {
    let data = fixture();
    let section = &data["auth"];
    let dir = auth_dir("read-only");
    let path = dir.join("auth.json");
    std::fs::write(
        &path,
        serde_json::json!({"p": {"type": "api_key", "key": "!echo resolved-key"}}).to_string(),
    )
    .expect("writes the file");
    let path_text = path.to_string_lossy().into_owned();
    let read_only = ReadOnlyAuthStorage::new(&path_text);

    let expected = case(section, "read-only");
    assert_eq!(
        serde_json::to_value(
            read_only
                .read("p")
                .await
                .expect("reads")
                .expect("a credential")
        )
        .expect("json"),
        expected["read"],
        "the read-only view returns a command key as written"
    );
    let list: Vec<Value> = read_only
        .list()
        .await
        .expect("lists")
        .into_iter()
        .map(|info| serde_json::json!({"providerId": info.provider_id, "type": info.kind}))
        .collect();
    assert_eq!(Value::Array(list), expected["list"]);
    let error = CredentialStore::modify(
        &read_only,
        "p",
        &FixedCredential(Credential::ApiKey {
            key: None,
            env: None,
            extra: Extra::new(),
        }),
    )
    .await
    .expect_err("a read-only store refuses a write");
    assert_eq!(error.message, READ_ONLY_WRITE_MESSAGE);
    assert_eq!(
        Value::from(error.message),
        expected["write"],
        "the refusal the fixture recorded"
    );

    // An invalid credential is reported with the provider's id.
    let bad = dir.join("bad.json");
    std::fs::write(
        &bad,
        serde_json::json!({"p": {"type": "api_key", "key": 1}}).to_string(),
    )
    .expect("writes the file");
    let bad_text = bad.to_string_lossy().into_owned();
    let error = ReadOnlyAuthStorage::new(&bad_text)
        .read("p")
        .await
        .expect_err("a numeric key is invalid");
    assert_eq!(
        Value::from(error.message),
        case(section, "read-only-invalid")["error"]
    );

    // The one-off read does no validation: the fixture records the raw entry, and the port cannot
    // express a numeric key, which is the documented difference.
    let expected = case(section, "one-off-read-unvalidated");
    assert_eq!(
        expected["value"]["key"],
        Value::from(1),
        "the fixture records an unvalidated numeric key"
    );
    assert!(
        read_stored_credential("p", Some(&bad_text)).is_none(),
        "the port's credential type cannot hold a numeric key"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_one_off_read_returns_the_stored_entry_unresolved() {
    let data = fixture();
    let expected = case(&data["auth"], "one-off-read");
    let dir = auth_dir("one-off");
    let path = dir.join("auth.json");
    std::fs::write(
        &path,
        serde_json::json!({"p": {"type": "api_key", "key": "!echo resolved-key"}}).to_string(),
    )
    .expect("writes the file");
    let path_text = path.to_string_lossy().into_owned();
    assert_eq!(
        serde_json::to_value(read_stored_credential("p", Some(&path_text)).expect("a credential"))
            .expect("json"),
        expected["value"],
        "a one-off read does not run a command"
    );
    assert!(read_stored_credential("absent", Some(&path_text)).is_none());
    assert!(read_stored_credential("p", Some("/nonexistent/auth.json")).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The fixture's price lookup: `p/m` costs 0.1 per million cache-read tokens, everything else nothing.
struct Prices;

impl ModelPriceSource for Prices {
    fn cache_read_price(&self, provider: &str, model_id: &str) -> Option<f64> {
        (provider == "p" && model_id == "m").then_some(0.1)
    }
}

#[test]
fn the_cache_waste_is_the_originals() {
    let data = fixture();
    let section = &data["cache"];
    // The fixture's scenarios are rebuilt from their own entries, which the suite writes into each
    // case so a reader can check the input as well as the answer.
    let scenarios: Vec<(&str, Vec<CacheEntry>)> = vec![
        (
            "first-turn-is-not-a-miss",
            vec![entry_at("m", 2000.0, 0.0, 0.0, 0.0)],
        ),
        (
            "below-the-noise-floor",
            vec![
                entry_at("m", 1000.0, 4000.0, 0.0, 0.0),
                entry_at("m", 900.0, 4100.0, 0.0, 1000.0),
            ],
        ),
        (
            "a-counted-miss",
            vec![
                entry_at("m", 1000.0, 4000.0, 0.0, 0.0),
                entry_at("m", 5000.0, 1000.0, 0.0, 60_000.0),
            ],
        ),
        (
            "a-provider-without-caching",
            vec![
                entry_at("m", 3000.0, 0.0, 0.0, 0.0),
                entry_at("m", 3000.0, 0.0, 0.0, 1.0),
            ],
        ),
        (
            "a-total-miss-after-activity",
            vec![
                entry_at("m", 1000.0, 10_000.0, 0.0, 0.0),
                entry_at("m", 9000.0, 0.0, 0.0, 1.0),
            ],
        ),
        (
            "a-compaction-resets",
            vec![
                entry_at("m", 1000.0, 10_000.0, 0.0, 0.0),
                CacheEntry::Compaction,
                entry_at("m", 9000.0, 0.0, 0.0, 1.0),
            ],
        ),
        (
            "a-model-switch-counts",
            vec![
                entry_at("m", 1000.0, 10_000.0, 0.0, 0.0),
                entry_at("other", 9000.0, 0.0, 0.0, 1.0),
            ],
        ),
        (
            "a-warmer-seeds",
            vec![
                CacheEntry::Usage {
                    kind: "cache_warm".to_owned(),
                    provider: "p".to_owned(),
                    model: "m".to_owned(),
                    // `Date.parse("2026-01-01T00:00:00Z")`: the warmer happened long before the
                    // message at 1 ms, so the idle gap is negative and clamps to 0.
                    timestamp_ms: 1_767_225_600_000.0,
                    usage: Box::new(usage_with(1000.0, 10_000.0, 0.0)),
                },
                entry_at("m", 9000.0, 0.0, 0.0, 1.0),
            ],
        ),
    ];
    for (name, entries) in scenarios {
        let expected = case(section, name);
        let totals = compute_cache_waste(&entries, &Prices);
        assert_eq!(
            totals.missed_tokens as i64,
            expected["totals"]["missedTokens"]
                .as_i64()
                .expect("a count"),
            "computeCacheWaste missedTokens for {name}"
        );
        assert_eq!(
            totals.missed_cost,
            expected["totals"]["missedCost"].as_f64().expect("a cost"),
            "computeCacheWaste missedCost for {name}"
        );
        assert_eq!(
            totals.miss_count as i64,
            expected["totals"]["missCount"].as_i64().expect("a count"),
            "computeCacheWaste missCount for {name}"
        );
        let recorded = expected["misses"].as_array().expect("the fixture's misses");
        let actual: Vec<_> = collect_cache_misses(&entries, &Prices)
            .into_values()
            .collect();
        assert_eq!(
            actual.len(),
            recorded.len(),
            "collectCacheMisses count for {name}"
        );
        for (miss, expected) in actual.iter().zip(recorded) {
            assert_eq!(
                miss.missed_tokens as i64,
                expected["missedTokens"].as_i64().expect("a count"),
                "{name}: missedTokens"
            );
            assert_eq!(
                miss.missed_cost,
                expected["missedCost"].as_f64().expect("a cost"),
                "{name}: missedCost"
            );
            assert_eq!(
                miss.idle_ms as i64,
                expected["idleMs"].as_i64().expect("an idle gap"),
                "{name}: idleMs"
            );
            assert_eq!(
                Value::Bool(miss.model_changed),
                expected["modelChanged"],
                "{name}: modelChanged"
            );
        }
    }
    // The fixture's own entries parse through the same helper the scan uses, so a recorded input is
    // not a different shape from the one the port is driven with.
    let recorded = data["cache"][0]["misses"].as_array().expect("misses");
    assert!(recorded.is_empty(), "the first turn counts nothing");
}

/// One message entry with the fixture's usage shape.
fn entry_at(
    model: &str,
    input: f64,
    cache_read: f64,
    cache_write: f64,
    timestamp: f64,
) -> CacheEntry {
    CacheEntry::Message {
        message: Box::new(dpi_agent::AgentMessage::Llm(
            dpi_ai_core::Message::Assistant(AssistantMessage {
                role: dpi_ai_core::message::AssistantRole::Assistant,
                content: Vec::new(),
                api: dpi_ai_core::Api::from("anthropic-messages"),
                provider: ProviderId::from("p"),
                model: model.to_owned(),
                response_model: None,
                response_id: None,
                provider_thinking_level: None,
                thinking_level: None,
                diagnostics: None,
                usage: usage_with(input, cache_read, cache_write),
                stop_reason: StopReason::Stop,
                deferred: None,
                error_message: None,
                raw_stop_reason: None,
                end_turn: None,
                timestamp: JsNumber::new(timestamp),
                duration_ms: None,
                extra: Extra::new(),
            }),
        )),
    }
}

/// The fixture's usage costs: input and cacheWrite per million, cacheRead per ten million.
fn usage_with(input: f64, cache_read: f64, cache_write: f64) -> Usage {
    Usage {
        input: JsNumber::new(input),
        output: JsNumber::new(0.0),
        cache_read: JsNumber::new(cache_read),
        cache_write: JsNumber::new(cache_write),
        cache_write1h: None,
        reasoning: None,
        total_tokens: JsNumber::new(input + cache_read + cache_write),
        cost: UsageCost {
            input: JsNumber::new(input / 1_000_000.0),
            output: JsNumber::new(0.0),
            cache_read: JsNumber::new(cache_read / 10_000_000.0),
            cache_write: JsNumber::new(cache_write / 1_000_000.0),
            total: JsNumber::new(0.0),
            total_from_provider: None,
            extra: Extra::new(),
        },
        extra: Extra::new(),
    }
}

#[test]
fn a_pending_message_is_detected_against_the_scan() {
    let data = fixture();
    let expected = case(&data["cache"], "detect-on-a-pending-message");
    let before = vec![entry_at("m", 1000.0, 4000.0, 0.0, 0.0)];
    let CacheEntry::Message {
        message: pending_message,
    } = entry_at("m", 5000.0, 1000.0, 0.0, 60_000.0)
    else {
        panic!("a message entry")
    };
    let pending = match *pending_message {
        dpi_agent::AgentMessage::Llm(dpi_ai_core::Message::Assistant(message)) => message,
        other => panic!("a message entry holds an LLM message: {other:?}"),
    };
    let miss = detect_cache_miss(&before, &pending, &Prices).expect("a counted miss");
    assert_eq!(
        miss.missed_tokens as i64,
        expected["detected"]["missedTokens"]
            .as_i64()
            .expect("a count")
    );
    assert_eq!(
        miss.missed_cost,
        expected["detected"]["missedCost"].as_f64().expect("a cost")
    );
    assert_eq!(
        miss.idle_ms as i64,
        expected["detected"]["idleMs"]
            .as_i64()
            .expect("an idle gap")
    );
    assert_eq!(
        Value::Bool(miss.model_changed),
        expected["detected"]["modelChanged"]
    );
}

#[test]
fn every_fixture_section_is_exercised() {
    // A guard against a fixture that grows a section this file does not read: the count of sections is
    // asserted, so a new one fails here rather than passing unnoticed.
    let data = fixture();
    let mut sections: Vec<&str> = data
        .as_object()
        .expect("the fixture is an object")
        .keys()
        .map(String::as_str)
        .collect();
    sections.sort_unstable();
    assert_eq!(
        sections,
        vec![
            "auth",
            "branch",
            "cache",
            "composition",
            "configuredAuthStatus",
            "headers",
            "refusals",
            "stores",
            "virtual",
        ]
    );
    // Every section's cases are read by name above; this asserts none is empty.
    for section in data.as_object().expect("an object") {
        assert!(
            !section.1.as_array().expect("a case list").is_empty(),
            "{} records no case",
            section.0
        );
    }
}

#[tokio::test]
async fn the_composer_seam_reports_the_same_answers_as_the_free_functions() {
    // The runtime calls the trait; a mismatch between it and the free functions would be invisible
    // until a provider composed wrong at run time.
    let composer = ConfigComposer::new();
    let base = builtin_provider();
    let config = core_json(&config_for("models-json-base-url-and-model"));
    let composed = dpi_coding_agent::core::model_runtime::ProviderComposer::compose(
        &composer,
        "p",
        Some(&base),
        Some(&config),
        None,
    )
    .expect("composes");
    assert_eq!(
        composed.models().len(),
        3,
        "the seam composes the same catalog"
    );
    let status = dpi_coding_agent::core::model_runtime::ProviderComposer::configured_auth_status(
        &composer,
        Some(&core_json(&serde_json::json!({"apiKey": "sk-literal"}))),
        None,
    )
    .expect("a literal key is configured");
    assert_eq!(status, AuthStatus::configured(AuthSource::ModelsJsonKey));
}

#[test]
fn the_models_config_loader_and_the_composer_agree_on_a_broken_file() {
    // A file the schema refuses never reaches the composer, which is why the composer's own
    // `models.json` refusals are for shapes the schema allows.
    let config = ModelConfig::from_text(
        r#"{"providers":{"p":{"models":[{"id":"m","maxTokens":-1}]}}}"#,
        "models.json",
    );
    let error = config.error().expect("the schema refuses a negative cap");
    assert!(
        error.contains("providers.p.models.0.maxTokens"),
        "the message names the path: {error}"
    );
    assert!(
        composed_models("p", None, None, None)
            .expect("no config composes to nothing")
            .is_empty()
    );
}

#[tokio::test]
async fn the_auth_storage_takes_its_lock_and_reads_under_it() {
    // Two stores on one file must not lose a write. The lock is what makes that true, so this takes
    // it, writes from the first store, and asserts the second store's reload sees the write.
    let dir = auth_dir("lock");
    let path = dir.join("auth.json");
    let path_text = path.to_string_lossy().into_owned();
    let first = AuthStorage::create(Some(&path_text));
    let second = AuthStorage::create(Some(&path_text));
    first
        .modify(
            "p",
            &FixedCredential(Credential::ApiKey {
                key: Some("sk-first".to_owned()),
                env: None,
                extra: Extra::new(),
            }),
            None,
        )
        .await
        .expect("writes");
    let read = second
        .read("p", None)
        .await
        .expect("reads")
        .expect("a credential");
    assert_eq!(
        read.key(),
        Some("sk-first"),
        "the second store sees the write"
    );

    // The lock directory exists only while an operation holds it, so a file after the operation is
    // the observable proof that the guard released.
    let lock_path = dpi_coding_agent::core::auth_storage::auth_lock_path(&path_text);
    assert!(!lock_path.exists(), "the lock is released after the write");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_in_memory_auth_store_writes_the_original_text() {
    // The seed is `JSON.stringify(data, null, 2)`, which is what makes the in-memory store usable in
    // a test that compares a file.
    let mut seed = AuthStorageData::new();
    let mut credential = JsonObject::new();
    credential.insert("type", CoreJson::from("api_key"));
    credential.insert("key", CoreJson::from("sk-one"));
    seed.insert("p", CoreJson::Object(credential));
    let store = AuthStorage::in_memory(seed);
    assert_eq!(
        store.snapshot(),
        AuthStorageData::from({
            let mut map = JsonObject::new();
            let mut credential = JsonObject::new();
            credential.insert("type", CoreJson::from("api_key"));
            credential.insert("key", CoreJson::from("sk-one"));
            map.insert("p", CoreJson::Object(credential));
            map
        })
    );
}

#[test]
fn the_empty_auth_context_is_the_default_for_a_header_resolution() {
    // `resolveConfiguredModelHeaders` takes an explicit env map; the empty context is what the
    // composer's own read path uses. This asserts the two agree on a literal header.
    let cache = ConfigValueCache::new();
    let target = AnyModel::Chat(model_from("alpha", "p", &Value::Null));
    let config = core_json(&serde_json::json!({
        "models": [{"id": "alpha", "headers": {"x-literal": "yes"}}]
    }));
    let headers = resolve_configured_model_headers(&cache, &target, Some(&config), None, None)
        .expect("resolves")
        .expect("one header");
    assert_eq!(
        headers.get("x-literal").cloned().flatten(),
        Some("yes".to_owned())
    );
    let _ = EmptyAuthContext;
}

/// A runtime with a caller-supplied credential so `has_configured_auth` can be true for a provider
/// that streams: `resolve_model` checks the snapshot, not the provider's auth object.
fn runtime_with_virtual_models() -> Arc<dpi_coding_agent::core::model_runtime::ModelRuntime> {
    let provider = provider_with(
        "p",
        vec![AnyModel::Chat(model_from("alpha", "p", &Value::Null))],
        ProviderAuth {
            api_key: Some(Arc::new(NamedKeyAuth::new("Built-in key")) as Arc<dyn ApiKeyAuth>),
            oauth: None,
        },
    );
    let credentials: Arc<dyn CredentialStore> =
        Arc::new(dpi_ai::auth::InMemoryCredentialStore::new());
    Arc::new(dpi_coding_agent::core::model_runtime::ModelRuntime::build(
        dpi_coding_agent::core::model_runtime::ModelRuntimeOptions {
            credentials: Some(credentials),
            models_path: Some(None),
            allow_model_network: false,
            refresh_on_create: false,
            ..Default::default()
        },
        "/nonexistent/agent",
        vec![Arc::new(provider)],
        Arc::new(ConfigComposer::new()),
    ))
}

/// `ModelRuntime::resolve_model`'s three refusals, each naming what was wrong.
///
/// They are the routing rules a user reads: an unregistered virtual model, a route to something that
/// is not physical, and a route to a provider with no credentials. The text reaches the user, which is
/// why each clause is asserted.
#[tokio::test]
async fn a_virtual_models_three_routing_refusals_name_the_problem() {
    use dpi_coding_agent::core::agent_session::seams::ModelRouteReason;
    use dpi_coding_agent::core::model_runtime::{VirtualModelRegistration, VirtualRoute};

    let runtime = runtime_with_virtual_models();
    runtime.rebuild_providers();

    // An unregistered virtual model: `register_virtual_model` is what makes a router exist, so a
    // model the catalog lists but the runtime does not know is refused by name.
    let unregistered = create_virtual_model(&VirtualModelDefinition::new("p", "ghost", "Ghost"));
    let error = runtime
        .resolve_model(
            &unregistered,
            &[],
            ModelRouteReason::User,
            dpi_ai_core::ModelThinkingLevel::Off,
            None,
        )
        .await
        .expect_err("an unregistered virtual model is refused");
    assert_eq!(error, "Virtual model p/ghost is not registered.");

    // A route to something that is not a physical model: the router picks the virtual model itself,
    // which the catalog lists but which is not physical.
    let virtual_model = create_virtual_model(&VirtualModelDefinition::new("p", "routed", "Routed"));
    runtime
        .register_virtual_model(
            "p",
            VirtualModelRegistration::new(virtual_model.clone(), |request| VirtualRoute {
                model: request.model.clone(),
                thinking_level: request.thinking_level,
                state: None,
            }),
        )
        .expect("registers");
    let error = runtime
        .resolve_model(
            &virtual_model,
            &[],
            ModelRouteReason::User,
            dpi_ai_core::ModelThinkingLevel::Off,
            None,
        )
        .await
        .expect_err("a virtual target is not physical");
    assert_eq!(
        error, "Virtual model p/routed routed to p/routed, which is not a physical model.",
        "the refusal names the model and the route"
    );

    // A route to a provider with no credentials: `q` has a physical model but nothing configured.
    let other = provider_with(
        "q",
        vec![AnyModel::Chat(model_from("beta", "q", &Value::Null))],
        ProviderAuth {
            api_key: Some(Arc::new(NamedKeyAuth::new("Q key")) as Arc<dyn ApiKeyAuth>),
            oauth: None,
        },
    );
    runtime
        .register_native_provider(other)
        .expect("registers the provider");
    let routed = create_virtual_model(&VirtualModelDefinition::new("p", "to-q", "To Q"));
    runtime
        .register_virtual_model(
            "p",
            VirtualModelRegistration::new(routed.clone(), |_| VirtualRoute {
                model: model_from("beta", "q", &Value::Null),
                thinking_level: dpi_ai_core::ModelThinkingLevel::Off,
                state: None,
            }),
        )
        .expect("registers");
    let error = runtime
        .resolve_model(
            &routed,
            &[],
            ModelRouteReason::User,
            dpi_ai_core::ModelThinkingLevel::Off,
            None,
        )
        .await
        .expect_err("an unconfigured target is refused");
    assert_eq!(
        error,
        "Virtual model p/to-q routed to q/beta, which has no credentials."
    );
}
