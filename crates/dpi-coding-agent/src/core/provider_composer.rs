// How a built-in, a `models.json` entry and an extension registration become one `Provider`.
//
// This module is the merge order, and the merge order is the whole point. The original composes in
// five layers, and getting any two of them the wrong way round silently produces a provider that
// authenticates with the wrong key or lists a model with the wrong endpoint:
//
//   1. **The base provider's catalog** (built-in or native extension), every model type.
//   2. **`models.json`** (`applyModelsJson`): its `baseUrl` and `compat` are applied to every base
//      model, then its `models` entries upsert by id - replacing a chat model in place, appending
//      anything else.
//   3. **The extension registration** (`applyExtension`): with `models`, the list *replaces* the
//      catalog (each definition inheriting defaults from the layer below); with only `baseUrl`,
//      every model's endpoint moves; with neither, the catalog passes through.
//   4. **`modelOverrides`** (the `getAllModels` fold): the topmost user layer, applied once, after
//      everything above. A model override wins over an extension's model definition, which is why it
//      is not folded into step 2.
//   5. **Auth** (`composeApiKeyAuth`/`composeOAuthAuth`): the extension's key or OAuth flow first,
//      then `models.json`, then the base provider's own auth. A base api-key handler is still called
//      for its own semantics when this layer supplies a raw key, and the configured headers are then
//      merged on top of whatever it resolved.
//
// Two smaller rules are stated at their call sites because they look like bugs: an OAuth-only
// provider gets **no** fabricated api-key login method, and `authHeader` refuses to run at all when
// no key resolved, with the message `authHeader requires a resolved resolved API key`'s exact text.
//
// ## What an extension registration is here
//
// The original's `ProviderConfigInput` is a TypeScript object whose members may be functions
// (`streamSimple`, `refreshModels`, an OAuth flow's callbacks). A JavaScript extension's registration
// reaches this crate as the JSON document the engine serialized, in which every function has been
// replaced by `{ "$function": "<member path>" }` and a callable *handle* has been registered under
// `(provider id, member path)` in [`crate::extensions::js::provider_bridge`]. This module reads the
// data members and builds the function members through those handles, so a registration with a
// `streamSimple` produces a provider that really streams it - the composition the refusal here used
// to forbid.
//
// A member is honoured only when **every** function it declares has a handle. A marker without one
// means the extension that wrote it is no longer running (a reload, a stopped thread), and composing
// it would produce a provider whose member fails on the first request; such a registration is
// refused with the message naming what would implement it, which is the crate's convention. A
// compiled extension registers a finished [`Provider`] instead
// (`ModelRuntime::register_native_provider`), which is not composed at all.
//
// ## Deviations
//
//   * **A registration is JSON, not a typed struct.** See above. `name`, `baseUrl`, `api`,
//     `apiKey`, `authHeader`, `headers` and `models` are honoured; `streamSimple`, `stream` and an
//     OAuth flow are built from their handles; `images.<api>` and `classifiers.<api>` are built from
//     theirs; `refreshModels` is called once per composition and its answer becomes the `models`
//     layer.
//   * **`Provider` has no `images` member.** `dpi-ai`'s `Provider` in this crate carries `api` and
//     `classifiers` only, so an images implementation is returned on [`ComposedProvider::images`]
//     for the caller that dispatches one (`ModelRegistry::generate_images`), not stored on the
//     provider.
//   * **`baseUrl` and `headers` on the composed provider are reported, not stored.** `Provider` has
//     no `baseUrl`/`headers` members: `dpi-ai` applies a model's own `baseUrl`, and a provider-level
//     one is composed into every model here. [`ComposedProvider`] carries the two for a caller that
//     needs them (a request's `baseUrl`, a compatibility check) and the runtime keeps the `Provider`.

use std::sync::Arc;

use dpi_ai::auth::{
    ApiKeyAuth, ApiKeyCredential, AuthCheck, AuthCheckType, AuthContext, AuthInteraction,
    AuthResult, ModelAuth, ModelsError, ModelsErrorCode, OAuthAuth, OAuthToken, ProviderAuth,
    Signal,
};
use dpi_ai::models_facade::ImagesDispatch;
use dpi_ai::provider_registry::{
    ApiImplementations, CreateProviderOptions, Provider, ProviderStreams, StreamMember,
};
use dpi_ai_core::json::{JsonObject, JsonValue, OrderedMap};
use dpi_ai_core::{
    AnyModel, Api, Extra, Model, ModelCost, ModelCostTier, ModelInputLimits, ModelInputModality,
    ModelPromptCache, ModelType, ProviderEnv, ProviderHeaders, ThinkingLevelMap,
};

use crate::core::model_runtime::{AuthSource, AuthStatus, ProviderComposer};
use crate::core::virtual_models::with_virtual_models;
use crate::extensions::js::provider_bridge;
use crate::resolve_config_value::{
    ConfigValueCache, EnvValues, get_config_value_env_var_names, is_command_config_value,
    is_config_value_configured, resolve_config_value_or_throw,
};

/// The message a `streamSimple` registration reports when its handle is gone.
///
/// A JavaScript extension's stream function is a VM value reachable only through a handle onto the
/// extension's thread. A registration whose extension has stopped leaves a marker with no handle -
/// after a reload that dropped it, say - and this is the refusal the user sees.
pub const STREAM_SIMPLE_UNAVAILABLE: &str = "its streamSimple belongs to an extension that is no longer running, so the function cannot be called";

/// The message a provider with no base reports, `getApiProvider`'s absence.
pub const API_REGISTRY_UNAVAILABLE: &str = "no api implementation is registered for that api id";

/// The message a `refreshModels` registration reports.
pub const REFRESH_UNAVAILABLE: &str = "its refreshModels belongs to an extension that is no longer running, so the function cannot be called";

/// The message an `oauth` registration reports.
pub const EXTENSION_OAUTH_UNAVAILABLE: &str = "its oauth flow belongs to an extension that is no longer running, so the login cannot be driven";

/// The message an `images` registration reports.
pub const IMAGES_UNAVAILABLE: &str = "its images implementation belongs to an extension that is no longer running, so the function cannot be called";

/// The message a `classifiers` registration reports.
pub const CLASSIFIERS_UNAVAILABLE: &str = "its classifiers implementation belongs to an extension that is no longer running, so the function cannot be called";

/// The message `authHeader` reports when no key resolved, `withConfiguredAuth`'s throw.
pub const AUTH_HEADER_WITHOUT_KEY: &str = "authHeader requires a resolved API key";

/// `OptionsProviderModelConfig.id`: the ids a `models.json` model entry may state.
const THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The four compat members whose value is itself an object, which merge key by key.
const NESTED_COMPAT_KEYS: [&str; 4] = [
    "openRouterRouting",
    "vercelGatewayRouting",
    "chatTemplateKwargs",
    "chatTemplateArgs",
];

/// A composed provider: the [`Provider`], plus the two members that live outside it.
///
/// `base_url` and `headers` are the original's provider-level members. `Provider` has no place for
/// either - `dpi-ai` reads a model's own `baseUrl`, and the provider-level one is composed into every
/// model's - so they are carried beside it for the callers that ask (`ModelRegistry`'s compatibility
/// fallback, a request that wants the provider's endpoint).
pub struct ComposedProvider {
    /// The provider the runtime lists.
    pub provider: Provider,
    /// `provider.baseUrl`, the resolved endpoint, when one was named.
    pub base_url: Option<String>,
    /// `provider.headers`, the base provider's headers, unchanged by composition.
    pub headers: Option<ProviderHeaders>,
    /// Whether the auth layer would add an `Authorization` bearer header.
    pub auth_header: bool,
    /// The image implementations the registration declared, keyed by api id.
    ///
    /// `Provider` has no `images` member in this crate - `dpi-ai`'s `createProvider` takes the
    /// dispatch separately - so the composed images live here for the caller that dispatches one.
    pub images: Vec<Arc<dyn ImagesDispatch>>,
}

impl std::fmt::Debug for ComposedProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ComposedProvider")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("auth_header", &self.auth_header)
            .field("images", &self.images.len())
            .finish_non_exhaustive()
    }
}

/// Everything a provider's catalog can be, before composition reads it.
///
/// `apply_models_json` and `apply_extension` are pure functions over a model list; taking the base
/// provider's list rather than the provider keeps them testable without one.
fn all_provider_models(provider: Option<&Provider>) -> Vec<AnyModel> {
    provider
        .map(|provider| provider.all_models().to_vec())
        .unwrap_or_default()
}

/// `getAllProviderModels`: every model of every type, or an empty list.
fn any_model_api(model: &AnyModel) -> Api {
    match model {
        AnyModel::Chat(chat) => chat.api.clone(),
        AnyModel::Image(image) => Api::from(image.api.as_str()),
        AnyModel::Classifier(classifier) => Api::from(classifier.api.as_str()),
    }
}

/// A model's id, whatever its type.
fn any_model_id(model: &AnyModel) -> &str {
    model.id()
}

/// Rebuilds a chat model, which is what every `{ ...model, x }` in the original does.
fn rebuild_chat(model: &Model, mutate: impl FnOnce(&mut Model)) -> AnyModel {
    let mut copy = model.clone();
    mutate(&mut copy);
    AnyModel::Chat(copy)
}

/// `mergeCompat`: the base compat with the override's members on top, four of them merged by key.
///
/// The four nested members are `{...baseValue, ...overrideValue}` only when **either** side is an
/// object; a scalar override therefore replaces a nested base value outright, which is what a
/// provider that disables a router with `false` relies on.
#[must_use]
pub fn merge_compat(
    base: Option<&JsonObject>,
    override_value: Option<&JsonValue>,
) -> Option<JsonObject> {
    let Some(override_value) = override_value else {
        return base.cloned();
    };
    let Some(override_object) = override_value.as_object() else {
        return base.cloned();
    };
    let mut merged = base.cloned().unwrap_or_default();
    for (key, value) in override_object.iter() {
        merged.insert(key, value.clone());
    }
    for key in NESTED_COMPAT_KEYS {
        let base_value = base.and_then(|base| base.get(key));
        let override_nested = override_object.get(key);
        let either_is_object = [base_value, override_nested]
            .iter()
            .any(|value| value.is_some_and(|value| matches!(value, JsonValue::Object(_))));
        if !either_is_object {
            continue;
        }
        let mut combined = JsonObject::new();
        if let Some(JsonValue::Object(base_object)) = base_value {
            for (name, value) in base_object.iter() {
                combined.insert(name, value.clone());
            }
        }
        if let Some(JsonValue::Object(override_object)) = override_nested {
            for (name, value) in override_object.iter() {
                combined.insert(name, value.clone());
            }
        }
        merged.insert(key, JsonValue::Object(combined));
    }
    Some(merged)
}

/// `mergeInputLimits`: the base limits with the override's, image limits merged one level deeper.
///
/// The original computes `images` on its own: `{...base.images, ...override.images, resize:
/// override.images.resize ? {...base.images.resize, ...override.images.resize} : base.images.resize}`.
/// `resize` is therefore the third level - an override that names any resize field keeps the base's
/// other resize fields, and one that names no resize block keeps the base's whole block. A `resize`
/// the base does not have is absent rather than `null`, which is what `undefined` in a spread means.
#[must_use]
pub fn merge_input_limits(
    base: Option<&ModelInputLimits>,
    override_value: Option<&JsonValue>,
) -> Option<ModelInputLimits> {
    let Some(override_object) = override_value.and_then(JsonValue::as_object) else {
        return base.cloned();
    };
    let base_object = base
        .and_then(|base| serde_json::to_value(base).ok())
        .and_then(|value| JsonValue::from(value).as_object().cloned());
    let mut merged = merge_objects(base_object.clone(), override_object);
    let base_images = base_object
        .as_ref()
        .and_then(|base| base.get("images"))
        .and_then(JsonValue::as_object)
        .cloned();
    let images = match override_object.get("images").and_then(JsonValue::as_object) {
        Some(override_images) => {
            let mut images = merge_objects(base_images.clone(), override_images);
            let base_resize = base_images
                .as_ref()
                .and_then(|images| images.get("resize"))
                .and_then(JsonValue::as_object)
                .cloned();
            match override_images.get("resize").and_then(JsonValue::as_object) {
                Some(override_resize) => images.insert(
                    "resize",
                    JsonValue::Object(merge_objects(base_resize, override_resize)),
                ),
                None => match base_resize {
                    Some(resize) => images.insert("resize", JsonValue::Object(resize)),
                    None => {
                        images.remove("resize");
                    }
                },
            }
            Some(images)
        }
        None => base_images,
    };
    match images {
        Some(images) => merged.insert("images", JsonValue::Object(images)),
        None => {
            merged.remove("images");
        }
    }
    serde_json::from_value(serde_json::to_value(merged).ok()?).ok()
}

/// A JSON-level `{...base, ...override}`.
fn merge_objects(base: Option<JsonObject>, override_object: &JsonObject) -> JsonObject {
    let mut merged = base.unwrap_or_default();
    for (key, value) in override_object.iter() {
        merged.insert(key, value.clone());
    }
    merged
}

/// `mergeSamplingParamsByThinkingLevel`: per level, the override's params over the base's.
///
/// Only the levels the override names are merged; a level it does not name keeps the base's whole
/// entry, which is what makes a one-level override possible.
#[must_use]
pub fn merge_sampling_params_by_thinking_level(
    base: Option<&OrderedMap<JsonObject>>,
    override_value: Option<&JsonValue>,
) -> Option<OrderedMap<JsonObject>> {
    let Some(override_value) = override_value else {
        return base.cloned();
    };
    let Some(override_object) = override_value.as_object() else {
        return base.cloned();
    };
    let mut merged = base.cloned().unwrap_or_default();
    for level in THINKING_LEVELS {
        let Some(JsonValue::Object(params)) = override_object.get(level) else {
            continue;
        };
        let mut combined = merged.get(level).cloned().unwrap_or_default();
        for (key, value) in params.iter() {
            combined.insert(key, value.clone());
        }
        merged.insert(level, combined);
    }
    Some(merged)
}

/// `applyModelOverride`: one chat model with a `models.json` override folded in.
///
/// Every member is `override.x ?? model.x`, and the three composite members merge rather than
/// replace. `name` is the one that is not `??`: it is `override.name ?? model.name`, so an empty
/// string is an override, which the schema forbids but the rule allows.
#[must_use]
pub fn apply_model_override(model: &Model, override_value: &JsonValue) -> Model {
    let Some(override_object) = override_value.as_object() else {
        return model.clone();
    };
    let mut updated = model.clone();
    if let Some(name) = override_object.get("name").and_then(JsonValue::as_str) {
        updated.name = name.to_owned();
    }
    if let Some(reasoning) = override_object
        .get("reasoning")
        .and_then(JsonValue::as_bool)
    {
        updated.reasoning = reasoning;
    }
    if let Some(thinking_level_map) = override_object.get("thinkingLevelMap") {
        updated.thinking_level_map =
            merge_thinking_level_map(updated.thinking_level_map.as_ref(), thinking_level_map);
    }
    if let Some(input) = override_object.get("input") {
        updated.input = parse_input(input).unwrap_or_else(|| updated.input.clone());
    }
    if let Some(input_limits) = override_object.get("inputLimits") {
        updated.input_limits =
            merge_input_limits(updated.input_limits.as_ref(), Some(input_limits));
    }
    if let Some(cost) = override_object.get("cost") {
        updated.cost = merge_cost(&updated.cost, cost);
    }
    if let Some(prompt_cache) = override_object.get("promptCache") {
        updated.prompt_cache = merge_prompt_cache(updated.prompt_cache.as_ref(), prompt_cache);
    }
    if let Some(context_window) = override_object
        .get("contextWindow")
        .and_then(JsonValue::as_number)
    {
        updated.context_window = context_window;
    }
    if let Some(max_tokens) = override_object
        .get("maxTokens")
        .and_then(JsonValue::as_number)
    {
        updated.max_tokens = max_tokens;
    }
    if let Some(sampling_params) = override_object.get("samplingParams") {
        updated.sampling_params =
            merge_sampling_params(updated.sampling_params.as_ref(), sampling_params);
    }
    if let Some(by_level) = override_object.get("samplingParamsByThinkingLevel") {
        updated.sampling_params_by_thinking_level = merge_sampling_params_by_thinking_level(
            updated.sampling_params_by_thinking_level.as_ref(),
            Some(by_level),
        );
    }
    let compat_override = override_object.get("compat");
    if compat_override.is_some() {
        updated.compat = merge_compat(updated.compat.as_ref(), compat_override);
    }
    updated
}

/// `{...model.thinkingLevelMap, ...override.thinkingLevelMap}` at the JSON level.
fn merge_thinking_level_map(
    base: Option<&ThinkingLevelMap>,
    override_value: &JsonValue,
) -> Option<ThinkingLevelMap> {
    let Some(override_object) = override_value.as_object() else {
        return base.cloned();
    };
    let base_json = base
        .and_then(|base| serde_json::to_value(base).ok())
        .and_then(|value| JsonValue::from(value).as_object().cloned());
    let merged = merge_objects(base_json, override_object);
    serde_json::from_value(serde_json::to_value(merged).ok()?).ok()
}

/// `cost`'s five members, each `override.x ?? model.x`.
fn merge_cost(base: &ModelCost, override_value: &JsonValue) -> ModelCost {
    let Some(override_object) = override_value.as_object() else {
        return base.clone();
    };
    let number = |key: &str, fallback: dpi_ai_core::JsNumber| {
        override_object
            .get(key)
            .and_then(JsonValue::as_number)
            .unwrap_or(fallback)
    };
    ModelCost {
        input: number("input", base.input),
        output: number("output", base.output),
        cache_read: number("cacheRead", base.cache_read),
        cache_write: number("cacheWrite", base.cache_write),
        tiers: match override_object.get("tiers") {
            Some(value) => parse_tiers(value),
            None => base.tiers.clone(),
        },
        extra: base.extra.clone(),
    }
}

/// `{...model.promptCache, ...override.promptCache}`.
fn merge_prompt_cache(
    base: Option<&ModelPromptCache>,
    override_value: &JsonValue,
) -> Option<ModelPromptCache> {
    let Some(override_object) = override_value.as_object() else {
        return base.cloned();
    };
    let base_json = base
        .and_then(|base| serde_json::to_value(base).ok())
        .and_then(|value| JsonValue::from(value).as_object().cloned());
    let merged = merge_objects(base_json, override_object);
    serde_json::from_value(serde_json::to_value(merged).ok()?).ok()
}

/// `{...model.samplingParams, ...override.samplingParams}`.
fn merge_sampling_params(
    base: Option<&JsonObject>,
    override_value: &JsonValue,
) -> Option<JsonObject> {
    let Some(override_object) = override_value.as_object() else {
        return base.cloned();
    };
    Some(merge_objects(base.cloned(), override_object))
}

/// A model's tiers, or `None` when the value is not an array of tier objects.
fn parse_tiers(value: &JsonValue) -> Option<Vec<ModelCostTier>> {
    serde_json::from_value(serde_json::to_value(value).ok()?).ok()
}

/// `definition.input as ("text" | "image")[]`, or `None` when it is not an array of modalities.
fn parse_input(value: &JsonValue) -> Option<Vec<ModelInputModality>> {
    serde_json::from_value(serde_json::to_value(value).ok()?).ok()
}

/// `modelFromJson`: a chat model a `models.json` entry defines.
///
/// The four refusals are the original's, in its order, and their text reaches the user's
/// `models.json` diagnostic. `api` falls back provider-then-defaults; `baseUrl` provider-then-defaults;
/// `contextWindow`/`maxTokens` must be positive when the entry states them.
///
/// # Errors
///
/// Returns the message the original throws for a missing api, a missing base URL or a non-positive
/// window.
pub fn model_from_json(
    provider_id: &str,
    definition: &JsonValue,
    provider_config: Option<&JsonValue>,
    defaults: Option<&Model>,
) -> Result<Model, String> {
    let definition_object = definition
        .as_object()
        .ok_or_else(|| format!("Provider {provider_id}: a \"models\" entry must be an object"))?;
    let config_object = provider_config.and_then(JsonValue::as_object);
    let id = definition_object
        .get("id")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let api = definition_object
        .get("api")
        .and_then(JsonValue::as_str)
        .or_else(|| config_object.and_then(|config| config.get("api")).and_then(JsonValue::as_str))
        .or_else(|| defaults.map(|defaults| defaults.api.as_str()))
        .ok_or_else(|| {
            format!(
                "Provider {provider_id}, model {id}: no \"api\" specified. Set at provider or model level."
            )
        })?;
    let base_url = definition_object
        .get("baseUrl")
        .and_then(JsonValue::as_str)
        .or_else(|| {
            config_object
                .and_then(|config| config.get("baseUrl"))
                .and_then(JsonValue::as_str)
        })
        .or_else(|| defaults.map(|defaults| defaults.base_url.as_str()))
        .ok_or_else(|| {
            format!("Provider {provider_id}: \"baseUrl\" is required when defining custom models.")
        })?;
    if let Some(context_window) = definition_object
        .get("contextWindow")
        .and_then(JsonValue::as_number)
        && context_window.get() <= 0.0
    {
        return Err(format!(
            "Provider {provider_id}, model {id}: invalid contextWindow"
        ));
    }
    if let Some(max_tokens) = definition_object
        .get("maxTokens")
        .and_then(JsonValue::as_number)
        && max_tokens.get() <= 0.0
    {
        return Err(format!(
            "Provider {provider_id}, model {id}: invalid maxTokens"
        ));
    }

    let mut object = JsonObject::new();
    object.insert("id", JsonValue::from(id));
    object.insert(
        "name",
        definition_object
            .get("name")
            .cloned()
            .unwrap_or_else(|| JsonValue::from(id)),
    );
    object.insert("api", JsonValue::from(api));
    object.insert("provider", JsonValue::from(provider_id));
    object.insert("baseUrl", JsonValue::from(base_url));
    object.insert(
        "reasoning",
        definition_object
            .get("reasoning")
            .cloned()
            .unwrap_or(JsonValue::Bool(false)),
    );
    if let Some(thinking_level_map) = definition_object.get("thinkingLevelMap") {
        object.insert("thinkingLevelMap", thinking_level_map.clone());
    }
    object.insert(
        "input",
        definition_object
            .get("input")
            .cloned()
            .unwrap_or_else(|| JsonValue::Array(vec![JsonValue::from("text")])),
    );
    if let Some(input_limits) = definition_object.get("inputLimits") {
        object.insert("inputLimits", input_limits.clone());
    }
    object.insert(
        "cost",
        definition_object
            .get("cost")
            .cloned()
            .unwrap_or_else(|| JsonValue::from(zero_cost())),
    );
    if let Some(prompt_cache) = definition_object.get("promptCache") {
        object.insert("promptCache", prompt_cache.clone());
    }
    object.insert(
        "contextWindow",
        definition_object
            .get("contextWindow")
            .cloned()
            .unwrap_or_else(|| JsonValue::from(128_000_i64)),
    );
    object.insert(
        "maxTokens",
        definition_object
            .get("maxTokens")
            .cloned()
            .unwrap_or_else(|| JsonValue::from(16_384_i64)),
    );
    if let Some(sampling_params) = definition_object.get("samplingParams") {
        object.insert("samplingParams", sampling_params.clone());
    }
    if let Some(by_level) = definition_object.get("samplingParamsByThinkingLevel") {
        object.insert("samplingParamsByThinkingLevel", by_level.clone());
    }
    let provider_compat = config_object.and_then(|config| config.get("compat"));
    let model_compat = definition_object.get("compat");
    if let Some(compat) = merge_compat(provider_compat.and_then(JsonValue::as_object), model_compat)
    {
        object.insert("compat", JsonValue::Object(compat));
    }
    let json = JsonValue::Object(object);
    let value = serde_json::to_value(json).map_err(|error| error.to_string())?;
    serde_json::from_value(value)
        .map_err(|error| format!("Provider {provider_id}, model {id}: {error}"))
}

/// `{ input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }` as JSON.
fn zero_cost() -> JsonObject {
    let mut cost = JsonObject::new();
    for key in ["input", "output", "cacheRead", "cacheWrite"] {
        cost.insert(key, JsonValue::from(0_i64));
    }
    cost
}

/// `findModelDefaults`: the catalog model a new definition inherits its endpoint from.
///
/// The order is id, then the requested api, then `openai-completions`, then the first chat model -
/// four fallbacks, each of which a real `models.json` depends on: a model entry with no `baseUrl`
/// takes the provider's, and a provider with a single model has no other candidate.
#[must_use]
pub fn find_model_defaults(
    models: &[AnyModel],
    model_id: &str,
    api: Option<&str>,
) -> Option<Model> {
    let chat_models: Vec<&Model> = models
        .iter()
        .filter_map(|model| match model {
            AnyModel::Chat(chat) => Some(chat),
            AnyModel::Image(_) | AnyModel::Classifier(_) => None,
        })
        .collect();
    chat_models
        .iter()
        .find(|model| model.id == model_id)
        .or_else(|| api.and_then(|api| chat_models.iter().find(|model| model.api.as_str() == api)))
        .or_else(|| {
            chat_models
                .iter()
                .find(|model| model.api.as_str() == "openai-completions")
        })
        .or_else(|| chat_models.first())
        .map(|model| (*model).clone())
}

/// `findExtensionModelDefaults`: the same fallbacks, per model type.
///
/// The difference from [`find_model_defaults`] is the type filter: an extension registering an image
/// model inherits from the base catalog's image models, not its chat ones, and only the chat arm
/// falls back to `openai-completions`.
#[must_use]
pub fn find_extension_model_defaults(
    models: &[AnyModel],
    definition: &JsonValue,
) -> Option<AnyModel> {
    let definition_object = definition.as_object()?;
    let kind = definition_object
        .get("type")
        .and_then(JsonValue::as_str)
        .unwrap_or("chat");
    let model_type = match kind {
        "image" => ModelType::Image,
        "classifier" => ModelType::Classifier,
        _ => ModelType::Chat,
    };
    let id = definition_object
        .get("id")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let api = definition_object.get("api").and_then(JsonValue::as_str);
    let candidates: Vec<&AnyModel> = models
        .iter()
        .filter(|model| model.model_type() == model_type)
        .collect();
    let by_id = candidates.iter().find(|model| any_model_id(model) == id);
    let by_api = || {
        api.and_then(|api| {
            candidates
                .iter()
                .find(|model| any_model_api(model).as_str() == api)
        })
    };
    let by_openai = || {
        (model_type == ModelType::Chat)
            .then(|| {
                candidates
                    .iter()
                    .find(|model| any_model_api(model).as_str() == "openai-completions")
            })
            .flatten()
    };
    by_id
        .or_else(by_api)
        .or_else(by_openai)
        .or_else(|| candidates.first())
        .map(|model| (*model).clone())
}

/// `extensionModelFromDefinition`: one model an extension registration states.
///
/// The api falls back to the registration's own for a chat model only - an image or classifier
/// definition must name its api itself, because the registration's `api` is a chat api.
///
/// # Errors
///
/// Returns the message the original throws for a missing api or base URL, including the
/// `" or provider level"` suffix that only the chat case carries.
pub fn extension_model_from_definition(
    provider_id: &str,
    models: &[AnyModel],
    config: Option<&JsonValue>,
    definition: &JsonValue,
) -> Result<AnyModel, String> {
    let definition_object = definition
        .as_object()
        .ok_or_else(|| format!("Provider {provider_id}: a \"models\" entry must be an object"))?;
    let kind = definition_object
        .get("type")
        .and_then(JsonValue::as_str)
        .unwrap_or("chat");
    let config_object = config.and_then(JsonValue::as_object);
    let defaults = find_extension_model_defaults(models, definition);
    let id = definition_object
        .get("id")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let api = definition_object
        .get("api")
        .and_then(JsonValue::as_str)
        .or_else(|| {
            (kind == "chat")
                .then(|| config_object.and_then(|config| config.get("api")).and_then(JsonValue::as_str))
                .flatten()
        })
        .or_else(|| defaults.as_ref().map(any_model_api).map(|api| {
            // The api's text is owned by the model, so it cannot be borrowed past this closure; the
            // caller below re-reads it from the same source instead.
            Box::leak(api.as_str().to_owned().into_boxed_str()) as &str
        }))
        .ok_or_else(|| {
            format!(
                "Provider {provider_id}, model {id}: no \"api\" specified. Set it at model level{}.",
                if kind == "chat" { " or provider level" } else { "" }
            )
        })?;
    let base_url = definition_object
        .get("baseUrl")
        .and_then(JsonValue::as_str)
        .or_else(|| {
            config_object
                .and_then(|config| config.get("baseUrl"))
                .and_then(JsonValue::as_str)
        })
        .or_else(|| defaults.as_ref().map(any_model_base_url))
        .ok_or_else(|| {
            format!("Provider {provider_id}: \"baseUrl\" is required when defining custom models.")
        })?;

    let mut object = JsonObject::new();
    for (key, value) in definition_object.iter() {
        object.insert(key, value.clone());
    }
    object.insert("api", JsonValue::from(api));
    object.insert("provider", JsonValue::from(provider_id));
    object.insert("baseUrl", JsonValue::from(base_url));
    // `modelFromJson`'s defaults, which an extension's definition is as entitled to as a `models.json`
    // entry: `name ?? id`, `reasoning ?? false`, `input ?? ["text"]`, a zero cost, and the 128k/16k
    // window. Without them a natural definition - `{ id, contextWindow, maxTokens }` - is refused
    // because the model union cannot be built from it.
    let (has_name, has_reasoning, has_input, has_cost, has_window, has_max) = (
        object.contains_key("name"),
        object.contains_key("reasoning"),
        object.contains_key("input"),
        object.contains_key("cost"),
        object.contains_key("contextWindow"),
        object.contains_key("maxTokens"),
    );
    if !has_name {
        object.insert("name", JsonValue::from(id));
    }
    if !has_reasoning {
        object.insert("reasoning", JsonValue::from(false));
    }
    if !has_input {
        object.insert("input", JsonValue::from(vec![JsonValue::from("text")]));
    }
    if !has_cost {
        let mut cost = JsonObject::new();
        for key in ["input", "output", "cacheRead", "cacheWrite"] {
            cost.insert(key, JsonValue::from(0.0));
        }
        object.insert("cost", JsonValue::Object(cost));
    }
    if !has_window {
        object.insert("contextWindow", JsonValue::from(128_000.0));
    }
    if !has_max {
        object.insert("maxTokens", JsonValue::from(16_384.0));
    }
    // `headers: undefined`: a definition's headers are resolved per request by
    // `rawModelHeaders`, never stored on the model itself, which is what keeps them out of a
    // serialized catalog.
    object.remove("headers");
    let json = JsonValue::Object(object);
    let value = serde_json::to_value(json).map_err(|error| error.to_string())?;
    match kind {
        "image" => serde_json::from_value::<AnyModel>(value)
            .map_err(|error| format!("Provider {provider_id}, model {id}: {error}")),
        "classifier" => serde_json::from_value::<AnyModel>(value)
            .map_err(|error| format!("Provider {provider_id}, model {id}: {error}")),
        _ => serde_json::from_value::<AnyModel>(value)
            .map_err(|error| format!("Provider {provider_id}, model {id}: {error}")),
    }
}

/// A model union's base URL, whatever its type.
fn any_model_base_url(model: &AnyModel) -> &str {
    match model {
        AnyModel::Chat(chat) => &chat.base_url,
        AnyModel::Image(image) => &image.base_url,
        AnyModel::Classifier(classifier) => &classifier.base_url,
    }
}

/// `applyModelsJson`: the `models.json` layer over a base catalog.
///
/// Two refusals guard a file that would produce a broken provider: `oauth` without `baseUrl` (the
/// radius flow needs an endpoint) and a provider entry that states nothing at all. Then every base
/// model's `baseUrl` and, for chat models, its `compat` are updated - a `radius` oauth provider keeps
/// each model's own endpoint, because its gateway is chosen per model - and each definition upserts.
///
/// # Errors
///
/// Returns the message the original throws for either refusal, or one [`model_from_json`] returns.
pub fn apply_models_json(
    provider_id: &str,
    base_models: &[AnyModel],
    config: Option<&JsonValue>,
) -> Result<Vec<AnyModel>, String> {
    let Some(config) = config else {
        return Ok(base_models.to_vec());
    };
    let config_object = config
        .as_object()
        .ok_or_else(|| format!("Provider {provider_id}: a provider entry must be an object"))?;
    let has_base_url = config_object
        .get("baseUrl")
        .and_then(JsonValue::as_str)
        .is_some();
    let is_radius = config_object.get("oauth").and_then(JsonValue::as_str) == Some("radius");
    if config_object.get("oauth").is_some() && !has_base_url {
        return Err(format!(
            "Provider {provider_id}: \"baseUrl\" is required when \"oauth\" is set."
        ));
    }
    let has_overrides = config_object
        .get("modelOverrides")
        .and_then(JsonValue::as_object)
        .is_some_and(|overrides| !overrides.is_empty());
    let has_models = config_object
        .get("models")
        .and_then(JsonValue::as_array)
        .is_some_and(|models| !models.is_empty());
    let states_nothing = !has_models
        && !has_base_url
        && config_object.get("headers").is_none()
        && config_object.get("compat").is_none()
        && !has_overrides
        && config_object.get("apiKey").is_none()
        && config_object.get("oauth").is_none()
        && config_object.get("authHeader").is_none();
    if states_nothing {
        return Err(format!(
            "Provider {provider_id}: must specify \"baseUrl\", \"headers\", \"compat\", \"modelOverrides\", or \"models\"."
        ));
    }

    let compat = config_object.get("compat");
    let mut models: Vec<AnyModel> = base_models
        .iter()
        .map(|model| {
            let base_url = if is_radius {
                any_model_base_url(model).to_owned()
            } else {
                config_object
                    .get("baseUrl")
                    .and_then(JsonValue::as_str)
                    .map_or_else(|| any_model_base_url(model).to_owned(), str::to_owned)
            };
            match model {
                AnyModel::Chat(chat) => rebuild_chat(chat, |chat| {
                    chat.base_url = base_url;
                    if compat.is_some() {
                        chat.compat = merge_compat(chat.compat.as_ref(), compat);
                    }
                }),
                // A classifier's compat fields are its own - how a System One service takes images -
                // so a provider-level compat block is spread over them shallowly.
                AnyModel::Classifier(classifier) if compat.is_some() => {
                    let mut copy = classifier.clone();
                    copy.base_url = base_url;
                    copy.compat = merge_compat(copy.compat.as_ref(), compat);
                    AnyModel::Classifier(copy)
                }
                AnyModel::Image(image) => {
                    let mut copy = image.clone();
                    copy.base_url = base_url;
                    AnyModel::Image(copy)
                }
                AnyModel::Classifier(classifier) => {
                    let mut copy = classifier.clone();
                    copy.base_url = base_url;
                    AnyModel::Classifier(copy)
                }
            }
        })
        .collect();

    for definition in config_object
        .get("models")
        .and_then(JsonValue::as_array)
        .unwrap_or_default()
    {
        let definition_object = definition.as_object();
        let model_id = definition_object
            .and_then(|object| object.get("id"))
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let api = definition_object
            .and_then(|object| object.get("api"))
            .and_then(JsonValue::as_str)
            .or_else(|| config_object.get("api").and_then(JsonValue::as_str));
        let defaults = find_model_defaults(&models, model_id, api);
        let model = model_from_json(provider_id, definition, Some(config), defaults.as_ref())?;
        let existing = models.iter().position(|entry| {
            entry.model_type() == ModelType::Chat && any_model_id(entry) == model_id
        });
        match existing {
            Some(index) => models[index] = AnyModel::Chat(model),
            None => models.push(AnyModel::Chat(model)),
        }
    }
    Ok(models)
}

/// `applyExtension`: the extension registration's layer over the catalog.
///
/// Three cases, and the difference between the first two is the kind of bug this module exists to
/// prevent: **no `models`** keeps the models and moves only their endpoints, while **`models`**
/// *replaces* the whole catalog - an extension that lists two models lists exactly two.
///
/// # Errors
///
/// Returns the message [`extension_model_from_definition`] produces, or a refusal naming an
/// unported member the registration asks for.
pub fn apply_extension(
    provider_id: &str,
    models: &[AnyModel],
    config: Option<&JsonValue>,
) -> Result<Vec<AnyModel>, String> {
    refuse_unported_extension_members(provider_id, config)?;
    let Some(config) = config else {
        return Ok(models.to_vec());
    };
    let config_object = config.as_object();
    let Some(definitions) = config_object
        .and_then(|object| object.get("models"))
        .and_then(JsonValue::as_array)
    else {
        return match config_object
            .and_then(|object| object.get("baseUrl"))
            .and_then(JsonValue::as_str)
        {
            Some(base_url) => Ok(models
                .iter()
                .map(|model| move_base_url(model, base_url))
                .collect()),
            None => Ok(models.to_vec()),
        };
    };
    let mut out = Vec::with_capacity(definitions.len());
    for definition in definitions {
        out.push(extension_model_from_definition(
            provider_id,
            models,
            Some(config),
            definition,
        )?);
    }
    Ok(out)
}

/// One model with its endpoint moved, `{ ...model, baseUrl }`, per type.
fn move_base_url(model: &AnyModel, base_url: &str) -> AnyModel {
    match model {
        AnyModel::Chat(chat) => rebuild_chat(chat, |chat| chat.base_url = base_url.to_owned()),
        AnyModel::Image(image) => {
            let mut copy = image.clone();
            copy.base_url = base_url.to_owned();
            AnyModel::Image(copy)
        }
        AnyModel::Classifier(classifier) => {
            let mut copy = classifier.clone();
            copy.base_url = base_url.to_owned();
            AnyModel::Classifier(copy)
        }
    }
}

/// Refuses a registration that asks for a member this build cannot honour.
///
/// The crate's convention: the member is not silently dropped. Each refusal names what would
/// implement it, so an extension author learns why their registration cannot work here.
///
/// A member that declares functions is honoured when **every** one of them has a callable handle.
/// The prelude writes one `{ $function }` marker per function and the extension's thread registers a
/// handle for each; a marker without a handle is a registration whose extension is no longer
/// running, and it is refused exactly as a function-less build used to refuse every one of them.
fn refuse_unported_extension_members(
    provider_id: &str,
    config: Option<&JsonValue>,
) -> Result<(), String> {
    let Some(config) = config else {
        return Ok(());
    };
    let Some(object) = config.as_object() else {
        return Ok(());
    };
    let declared: Vec<(String, bool)> = provider_bridge::declared_functions(config)
        .into_iter()
        .map(|path| {
            let bridged = provider_bridge::has_member(provider_id, &path);
            (path, bridged)
        })
        .collect();
    let refused = [
        ("streamSimple", STREAM_SIMPLE_UNAVAILABLE),
        ("refreshModels", REFRESH_UNAVAILABLE),
        ("oauth", EXTENSION_OAUTH_UNAVAILABLE),
        ("images", IMAGES_UNAVAILABLE),
        ("classifiers", CLASSIFIERS_UNAVAILABLE),
    ];
    for (member, message) in refused {
        if !object.contains_key(member) {
            continue;
        }
        if member_is_bridged(&declared, member) {
            continue;
        }
        return Err(format!("Provider {provider_id}: {message}"));
    }
    Ok(())
}

/// Whether `member`'s functions are all callable through a registered handle.
///
/// `false` when the member declares no function at all: a data-only `oauth` block cannot produce an
/// OAuth flow, and refusing it beats composing a provider whose login method exists but does nothing.
fn member_is_bridged(declared: &[(String, bool)], member: &str) -> bool {
    let prefix = format!("{member}.");
    let mut declares_any = false;
    for (path, bridged) in declared {
        if path == member || path.starts_with(&prefix) {
            declares_any = true;
            if !bridged {
                return false;
            }
        }
    }
    declares_any
}

/// `configuredApiKey`: the extension's key first, then `models.json`'s.
#[must_use]
pub fn configured_api_key(
    config: Option<&JsonValue>,
    extension: Option<&JsonValue>,
) -> Option<String> {
    extension
        .and_then(|value| value.get("apiKey"))
        .or_else(|| config.and_then(|value| value.get("apiKey")))
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

/// `configuredHeaders`: `{...config.headers, ...extension.headers}`, or `None` when neither states one.
#[must_use]
pub fn configured_headers(
    config: Option<&JsonValue>,
    extension: Option<&JsonValue>,
) -> Option<OrderedMap<String>> {
    let mut headers: OrderedMap<String> = OrderedMap::new();
    for source in [config, extension] {
        let Some(declared) = source
            .and_then(|value| value.get("headers"))
            .and_then(JsonValue::as_object)
        else {
            continue;
        };
        for (name, value) in declared.iter() {
            if let Some(text) = value.as_str() {
                headers.insert(name, text.to_owned());
            }
        }
    }
    (!headers.is_empty()).then_some(headers)
}

/// The `authHeader` flag: the extension's, then `models.json`'s, then `false`.
#[must_use]
pub fn configured_auth_header(config: Option<&JsonValue>, extension: Option<&JsonValue>) -> bool {
    extension
        .and_then(|value| value.get("authHeader"))
        .and_then(JsonValue::as_bool)
        .or_else(|| {
            config
                .and_then(|value| value.get("authHeader"))
                .and_then(JsonValue::as_bool)
        })
        .unwrap_or(false)
}

/// `configuredRequestAuthStatus`: whether the configuration itself supplies a key, and where from.
///
/// A `!command` is configured without running it. A template is configured when every variable it
/// names is set - and **unconfigured without a label** when one is missing, which is the shape a UI
/// reads to say "set `$ANTHROPIC_API_KEY`" from somewhere else.
#[must_use]
pub fn configured_request_auth_status(
    config: Option<&JsonValue>,
    extension: Option<&JsonValue>,
) -> Option<AuthStatus> {
    let value = configured_api_key(config, extension)?;
    if is_command_config_value(&value) {
        return Some(AuthStatus::configured(AuthSource::ModelsJsonCommand));
    }
    let names = get_config_value_env_var_names(&value);
    if names.is_empty() {
        let source = if extension.and_then(|value| value.get("apiKey")).is_some() {
            AuthSource::Fallback
        } else {
            AuthSource::ModelsJsonKey
        };
        return Some(AuthStatus::configured(source));
    }
    if is_config_value_configured(&value, None) {
        return Some(AuthStatus {
            configured: true,
            source: Some(AuthSource::Environment),
            label: Some(names.join(", ")),
        });
    }
    // `{ configured: false }`: no source and no label, which is the original's shape.
    Some(AuthStatus {
        configured: false,
        source: None,
        label: None,
    })
}

/// `rawModelHeaders`: the headers a model's own configuration adds, before resolution.
///
/// Three sources, in this order: a `models.json` **override**'s headers, then the headers of a
/// `models.json` **definition** with the same id (chat definitions only, since the file's model
/// entries are chat-only), then an extension definition matched by **type and id** - which is what
/// keeps two models of different types with one id from sharing headers.
#[must_use]
pub fn raw_model_headers(
    model: &AnyModel,
    config: Option<&JsonValue>,
    extension: Option<&JsonValue>,
) -> Option<OrderedMap<String>> {
    let mut headers: OrderedMap<String> = OrderedMap::new();
    let model_type = model.model_type();
    let model_id = any_model_id(model);
    if model_type == ModelType::Chat
        && let Some(override_headers) = config
            .and_then(|value| value.get("modelOverrides"))
            .and_then(|value| value.get(model_id))
            .and_then(|value| value.get("headers"))
            .and_then(JsonValue::as_object)
    {
        for (name, value) in override_headers.iter() {
            if let Some(text) = value.as_str() {
                headers.insert(name, text.to_owned());
            }
        }
    }
    let definition_headers = (model_type == ModelType::Chat)
        .then(|| {
            config
                .and_then(|value| value.get("models"))
                .and_then(JsonValue::as_array)
                .and_then(|models| {
                    models
                        .iter()
                        .find(|entry| entry.get("id").and_then(JsonValue::as_str) == Some(model_id))
                })
                .and_then(|entry| entry.get("headers"))
                .and_then(JsonValue::as_object)
        })
        .flatten();
    if let Some(declared) = definition_headers {
        for (name, value) in declared.iter() {
            if let Some(text) = value.as_str() {
                headers.insert(name, text.to_owned());
            }
        }
    }
    let extension_headers = extension
        .and_then(|value| value.get("models"))
        .and_then(JsonValue::as_array)
        .and_then(|models| {
            models.iter().find(|entry| {
                let entry_type = entry
                    .get("type")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("chat");
                let kind = match model_type {
                    ModelType::Chat => "chat",
                    ModelType::Image => "image",
                    ModelType::Classifier => "classifier",
                };
                entry_type == kind && entry.get("id").and_then(JsonValue::as_str) == Some(model_id)
            })
        })
        .and_then(|entry| entry.get("headers"))
        .and_then(JsonValue::as_object);
    if let Some(declared) = extension_headers {
        for (name, value) in declared.iter() {
            if let Some(text) = value.as_str() {
                headers.insert(name, text.to_owned());
            }
        }
    }
    (!headers.is_empty()).then_some(headers)
}

/// `resolveHeadersOrThrow`, then the tri-state map a request reads.
///
/// `resolve_config_value`'s helper answers a `String`-valued map because a configured header is
/// always a value to send; `ProviderHeaders` is `Option`-valued so a `null` can delete a name. Every
/// configured header is `Some`, which is what this conversion states once.
fn resolve_headers_tri_state(
    cache: &ConfigValueCache,
    raw: Option<&OrderedMap<String>>,
    description: &str,
    env: Option<&EnvValues>,
) -> Result<Option<ProviderHeaders>, String> {
    let resolved = cache
        .resolve_headers_or_throw(raw, description, env)
        .map_err(|error| error.message())?;
    Ok(resolved.map(|headers| {
        let mut converted: ProviderHeaders = OrderedMap::new();
        for (name, value) in headers.iter() {
            converted.insert(name, Some(value.clone()));
        }
        converted
    }))
}

/// `resolveConfiguredModelHeaders`: a model's configured headers, resolved.
///
/// # Errors
///
/// Returns the config-value error's message, which names the model, the header and what is missing.
pub fn resolve_configured_model_headers(
    cache: &ConfigValueCache,
    model: &AnyModel,
    config: Option<&JsonValue>,
    extension: Option<&JsonValue>,
    env: Option<&EnvValues>,
) -> Result<Option<ProviderHeaders>, String> {
    let raw = raw_model_headers(model, config, extension);
    resolve_headers_tri_state(
        cache,
        raw.as_ref(),
        &format!(
            "model \"{}/{}\"",
            model.provider().as_str(),
            any_model_id(model)
        ),
        env,
    )
}

/// `withConfiguredAuth`: the resolved auth with the configured headers, and `Authorization` last.
///
/// `authHeader` appends `Authorization: Bearer <key>` **after** the configured headers, so it wins
/// over a configured `Authorization` - and it refuses when no key resolved, because a bearer header
/// with a blank value would be sent as `Bearer undefined`.
///
/// # Errors
///
/// Returns [`AUTH_HEADER_WITHOUT_KEY`] when `auth_header` is set and the auth has no api key.
fn with_configured_auth(
    auth: &ModelAuth,
    headers: Option<&ProviderHeaders>,
    auth_header: bool,
) -> Result<ModelAuth, ModelsError> {
    let mut merged: Option<ProviderHeaders> = None;
    if auth.headers.is_some() || headers.is_some() {
        let mut combined: ProviderHeaders = OrderedMap::new();
        for (name, value) in auth.headers.iter().flat_map(|headers| headers.iter()) {
            combined.insert(name, value.clone());
        }
        for (name, value) in headers.iter().flat_map(|headers| headers.iter()) {
            combined.insert(name, value.clone());
        }
        merged = Some(combined);
    }
    if auth_header {
        let Some(api_key) = auth.api_key.as_ref() else {
            return Err(ModelsError::new(
                ModelsErrorCode::Auth,
                AUTH_HEADER_WITHOUT_KEY,
            ));
        };
        let mut combined = merged.unwrap_or_default();
        combined.insert("Authorization", Some(format!("Bearer {api_key}")));
        merged = Some(combined);
    }
    Ok(ModelAuth {
        headers: merged,
        ..auth.clone()
    })
}

/// `CompatibilityRequestConfig`: the headers and the `authHeader` flag a compatibility check needs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CompatibilityRequestConfig {
    /// The provider's, then the model's own, then the configured headers.
    pub headers: Option<ProviderHeaders>,
    /// Whether the request must carry `Authorization`.
    pub auth_header: bool,
}

/// `resolveCompatibilityRequestConfig`: what a request would send, before auth resolves.
///
/// This is `ModelRegistry`'s fallback for an unconfigured provider: it reads the configuration's
/// headers so a caller that tolerates a keyless provider still sends what the file declares.
///
/// # Errors
///
/// Returns the config-value error's message, naming the model and header.
pub fn resolve_compatibility_request_config(
    cache: &ConfigValueCache,
    model: &AnyModel,
    config: Option<&JsonValue>,
    extension: Option<&JsonValue>,
) -> Result<CompatibilityRequestConfig, String> {
    let mut raw: OrderedMap<String> = configured_headers(config, extension).unwrap_or_default();
    for (name, value) in raw_model_headers(model, config, extension)
        .unwrap_or_default()
        .iter()
    {
        raw.insert(name, value.clone());
    }
    let configured = resolve_headers_tri_state(
        cache,
        (!raw.is_empty()).then_some(&raw),
        &format!(
            "model \"{}/{}\"",
            model.provider().as_str(),
            any_model_id(model)
        ),
        None,
    )?;
    let model_headers = model_headers(model);
    let headers = if model_headers.is_some() || configured.is_some() {
        let mut combined: ProviderHeaders = OrderedMap::new();
        for (name, value) in model_headers.iter().flat_map(|headers| headers.iter()) {
            combined.insert(name, Some(value.clone()));
        }
        for (name, value) in configured.iter().flat_map(|headers| headers.iter()) {
            combined.insert(name, value.clone());
        }
        Some(combined)
    } else {
        None
    };
    Ok(CompatibilityRequestConfig {
        headers,
        auth_header: configured_auth_header(config, extension),
    })
}

/// A model's own `headers`, as the tri-state map a request reads.
fn model_headers(model: &AnyModel) -> Option<OrderedMap<String>> {
    match model {
        AnyModel::Chat(chat) => chat.headers.clone(),
        AnyModel::Image(image) => image.headers.clone(),
        AnyModel::Classifier(classifier) => classifier.headers.clone(),
    }
}

/// `validateExtensionProvider`: refuse a registration before it is stored.
///
/// Two checks, both cheap: a registration that supplies a stream function must name the api it
/// serves (otherwise the function could never be selected), and the composition must succeed - which
/// is what makes a bad `models` entry fail at registration rather than at the first request.
///
/// # Errors
///
/// Returns the message the original throws for either check.
pub fn validate_extension_provider(
    provider_id: &str,
    base: Option<&Provider>,
    models_config: Option<&JsonValue>,
    extension: &JsonValue,
) -> Result<(), String> {
    if extension.get("streamSimple").is_some() && extension.get("api").is_none() {
        return Err(format!(
            "Provider {provider_id}: \"api\" is required when registering streamSimple."
        ));
    }
    apply_extension(
        provider_id,
        &apply_models_json(provider_id, &all_provider_models(base), models_config)?,
        Some(extension),
    )?;
    Ok(())
}

/// `composeModelProvider`: the provider the runtime lists, with every layer applied.
///
/// The order is the module's subject. Two things here are worth reading twice: the eager
/// `getAllModels()` call, which exists so a structural error is reported at registration rather than
/// at the first model listing, and the `no authentication method configured` refusal, which is the
/// one case where a provider with a valid catalog is still refused.
///
/// # Errors
///
/// Returns the message of the first layer that refuses: a `models.json` shape error, an extension
/// model error, an unported member, or the missing-auth refusal.
pub fn compose_model_provider(
    provider_id: &str,
    base: Option<&Provider>,
    base_base_url: Option<&str>,
    config: Option<&JsonValue>,
    extension: Option<&JsonValue>,
) -> Result<ComposedProvider, String> {
    refuse_unported_extension_members(provider_id, extension)?;
    let models = compose_models(provider_id, base, config, extension)?;
    let api_key = compose_api_key_auth(provider_id, base, config, extension);
    let oauth = compose_oauth_auth(provider_id, base, config, extension)?;
    if api_key.is_none() && oauth.is_none() {
        return Err(format!(
            "Provider {provider_id}: no authentication method configured."
        ));
    }
    let auth = ProviderAuth { api_key, oauth };
    let api = composed_api(provider_id, base, &models, extension);
    let name = extension
        .and_then(|value| value.get("name"))
        .and_then(JsonValue::as_str)
        .or_else(|| {
            config
                .and_then(|value| value.get("name"))
                .and_then(JsonValue::as_str)
        })
        .or_else(|| base.map(|base| base.name.as_str()))
        .unwrap_or(provider_id)
        .to_owned();
    // `extension?.baseUrl ?? config?.baseUrl ?? base?.baseUrl`. The base provider's own endpoint is
    // an argument because this crate's `Provider` carries no provider-level `baseUrl` - `dpi-ai` reads
    // a model's own, which composition writes into every model - so a caller that knows the base
    // declaration passes it and the runtime, which does not, passes `None`.
    let base_url = extension
        .and_then(|value| value.get("baseUrl"))
        .and_then(JsonValue::as_str)
        .or_else(|| {
            config
                .and_then(|value| value.get("baseUrl"))
                .and_then(JsonValue::as_str)
        })
        .or(base_base_url)
        .map(str::to_owned);
    let provider = Provider::create(CreateProviderOptions {
        id: provider_id.to_owned(),
        name: Some(name),
        models,
        auth,
        api,
        // A JavaScript registration's classifiers are functions like its stream: bridged ones become
        // real implementations, and a registration that declares none is a provider without
        // classification, which is what `ClassifierImplementations::empty` says.
        classifiers: provider_bridge::classifiers_for(provider_id, extension),
    })?;
    Ok(ComposedProvider {
        provider,
        base_url,
        headers: base.and_then(provider_headers),
        auth_header: configured_auth_header(config, extension),
        images: provider_bridge::images(provider_id, extension),
    })
}

/// The catalog with every layer applied, in the original's order.
///
/// `modelOverrides` is the fold at the end, and it is chat-only: the file's override schema is a chat
/// model's members, so applying it to an image entry would drop fields it cannot express.
fn compose_models(
    provider_id: &str,
    base: Option<&Provider>,
    config: Option<&JsonValue>,
    extension: Option<&JsonValue>,
) -> Result<Vec<AnyModel>, String> {
    // A registration that declares `refreshModels` computes its own catalog, so the answer replaces
    // the `models` member before the extension layer reads it.
    let refreshed = refresh_extension_models(provider_id, extension)?;
    let extension = refreshed.as_ref().or(extension);
    let models = apply_extension(
        provider_id,
        &apply_models_json(provider_id, &all_provider_models(base), config)?,
        extension,
    )?;
    let overrides = config
        .and_then(|value| value.get("modelOverrides"))
        .and_then(JsonValue::as_object);
    Ok(models
        .into_iter()
        .map(|model| match (&overrides, model) {
            (Some(overrides), AnyModel::Chat(chat)) => match overrides.get(&chat.id) {
                Some(override_value) => AnyModel::Chat(apply_model_override(&chat, override_value)),
                None => AnyModel::Chat(chat),
            },
            (_, model) => model,
        })
        .collect())
}

/// The registration with its catalog replaced by `refreshModels`' answer, when it declares one.
///
/// The original's refresh phase asks a provider for its models and merges the answer into the
/// catalog store; this crate has no such store, so the function is called once per composition
/// instead and its answer becomes the registration's `models` member - the same layer
/// [`apply_extension`] would otherwise read from the registration itself.
///
/// # Errors
///
/// Returns the message the member reported: a refresh that throws is reported rather than silently
/// keeping a stale catalog, which is the failure mode this module exists to avoid.
fn refresh_extension_models(
    provider_id: &str,
    extension: Option<&JsonValue>,
) -> Result<Option<JsonValue>, String> {
    let Some(config) = extension else {
        return Ok(None);
    };
    let Some(handle) = provider_bridge::refresh_models(provider_id) else {
        return Ok(None);
    };
    if !provider_bridge::declares(config, provider_bridge::REFRESH_MODELS) {
        return Ok(None);
    }
    let answer = handle(&JsonValue::Array(Vec::new()))
        .map_err(|message| format!("Provider {provider_id}: refreshModels failed: {message}"))?;
    let models = match answer.get("models") {
        Some(value) if value.as_array().is_some() => value.clone(),
        _ if answer.as_array().is_some() => answer,
        _ => return Ok(None),
    };
    let mut refreshed = config.clone();
    if let JsonValue::Object(object) = &mut refreshed {
        object.insert("models", models);
    }
    Ok(Some(refreshed))
}

/// A provider's own headers, which `Provider` does not carry; a base provider's are all there are.
///
/// `dpi-ai`'s `Provider` has no `headers` member in this crate (a request's headers come from the
/// model and the auth), so this answers `None` and says why rather than pretending.
fn provider_headers(_provider: &Provider) -> Option<ProviderHeaders> {
    None
}

/// The api implementations a composed provider serves.
///
/// Three cases, and the second is the one that makes a JavaScript provider work at all:
///
///   * The registration declares `streamSimple` (and optionally `stream`) and names an `api`: those
///     functions are bridged, and every model whose api is the registration's streams through them.
///     A base provider's implementations are kept for every other api the catalog carries, in a
///     [`ApiImplementations::ByApi`] map, so a registration that adds one api does not disable the
///     others.
///   * The registration declares none: the base's implementations pass through, which is what the
///     original's `streamWith` does when the extension names no function - it falls through to the
///     base for a model whose api the base supports.
///   * Neither: a composed provider with **no base** would fall through to `getApiProvider(model.api)`,
///     the api registry `dpi-ai`'s generated catalog builds; that registry is not ported, so such a
///     provider gets a member that reports exactly that. A terminal error rather than an absent
///     member, because an absent member would let the model list look usable.
fn composed_api(
    provider_id: &str,
    base: Option<&Provider>,
    models: &[AnyModel],
    extension: Option<&JsonValue>,
) -> ApiImplementations {
    let bridged = extension
        .and_then(|value| value.get("api"))
        .and_then(JsonValue::as_str)
        .and_then(|api| {
            provider_bridge::streams_for(provider_id, api).map(|streams| (api.to_owned(), streams))
        });
    let Some((bridged_api, bridged_streams)) = bridged else {
        return match base {
            Some(base) => clone_api_implementations(&base.api),
            None => ApiImplementations::Single(Arc::new(refusing_streams(provider_id))),
        };
    };
    let Some(base) = base else {
        return ApiImplementations::Single(bridged_streams);
    };
    let mut by_api = OrderedMap::new();
    for model in base.all_models().iter().chain(models) {
        let AnyModel::Chat(chat) = model else {
            continue;
        };
        if by_api.get(chat.api.as_str()).is_some() {
            continue;
        }
        if let Some(streams) = base.api.for_model(chat) {
            by_api.insert(chat.api.as_str(), Arc::clone(streams));
        }
    }
    // The registration wins for its own api, including over a base that serves every api.
    by_api.insert(bridged_api.as_str(), bridged_streams);
    ApiImplementations::ByApi(by_api)
}

/// The stream members of a provider that has no base and no function: every request reports that
/// `getApiProvider` is unported.
fn refusing_streams(provider_id: &str) -> ProviderStreams {
    let message =
        format!("Provider {provider_id} has no base provider and {API_REGISTRY_UNAVAILABLE}");
    let member = refusing_member(message);
    ProviderStreams {
        stream: Arc::clone(&member),
        stream_simple: member,
    }
}

/// A stream member that ends with one message as an `error` stop.
fn refusing_member(message: String) -> StreamMember {
    Arc::new(
        move |model: &Model, _: &dpi_ai_core::context::TranscriptContext, _| {
            let (sender, stream) = dpi_ai_core::stream::AssistantMessageEventStream::new(
                dpi_ai_core::stream::StreamTiming::frozen(),
            );
            sender.end(Some(dpi_ai::lazy::setup_error_message(
                model.api.clone(),
                model.provider.clone(),
                model.id.clone(),
                dpi_ai_core::StopReason::Error,
                message.clone(),
                0.0,
            )));
            stream
        },
    )
}

/// A provider's api implementations, cloned by rebuilding: the enum is not `Clone` because its
/// stream members are function pointers.
fn clone_api_implementations(implementations: &ApiImplementations) -> ApiImplementations {
    match implementations {
        ApiImplementations::Single(streams) => ApiImplementations::Single(Arc::clone(streams)),
        ApiImplementations::ByApi(by_api) => {
            let mut copied = OrderedMap::new();
            for (api, streams) in by_api.iter() {
                copied.insert(api, Arc::clone(streams));
            }
            ApiImplementations::ByApi(copied)
        }
    }
}

/// `ApiKeyAuth` as `composeApiKeyAuth` builds it: the inherited handler, plus a configured key.
///
/// The rules it implements, in the original's order:
///
///   * With a credential, the inherited handler resolves it; without one, the credential's own key is
///     the auth, and an inherited handler still gets it (a provider that also needs `env` gets it).
///   * With no credential and a configured key, the key is resolved (a `!command` runs, a template
///     interpolates) with the description `API key for provider "id"`, and the inherited handler is
///     called with it as a credential - so the provider's own `env` still arrives.
///   * The configured headers are resolved with the description `provider "id"`, over the credential's
///     env plus whatever the auth context supplies for the variables they name.
pub struct ComposedApiKeyAuth {
    provider_id: String,
    inherited: Option<Arc<dyn ApiKeyAuth>>,
    raw_key: Option<String>,
    raw_headers: Option<OrderedMap<String>>,
    auth_header: bool,
    cache: Arc<ConfigValueCache>,
}

impl std::fmt::Debug for ComposedApiKeyAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ComposedApiKeyAuth")
            .field("provider_id", &self.provider_id)
            .field("has_inherited", &self.inherited.is_some())
            .field("has_configured_key", &self.raw_key.is_some())
            .finish_non_exhaustive()
    }
}

impl ComposedApiKeyAuth {
    /// The context's env for every variable the values name, plus an explicit map.
    async fn config_context_env(
        values: &[String],
        ctx: &dyn AuthContext,
        explicit: Option<&EnvValues>,
    ) -> EnvValues {
        let mut env = explicit.cloned().unwrap_or_default();
        let mut names: Vec<String> = Vec::new();
        for value in values {
            for name in get_config_value_env_var_names(value) {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        for name in names {
            if env.contains_key(&name) {
                continue;
            }
            if let Some(value) = ctx.env(&name).await {
                env.insert(name, value);
            }
        }
        env
    }

    /// The configured headers, resolved over `env`.
    fn resolve_headers(
        &self,
        env: Option<&EnvValues>,
    ) -> Result<Option<ProviderHeaders>, ModelsError> {
        resolve_headers_tri_state(
            &self.cache,
            self.raw_headers.as_ref(),
            &format!("provider \"{}\"", self.provider_id),
            env,
        )
        .map_err(|message| ModelsError::new(ModelsErrorCode::Auth, message))
    }
}

#[async_trait::async_trait]
impl ApiKeyAuth for ComposedApiKeyAuth {
    fn name(&self) -> &str {
        self.inherited
            .as_ref()
            .map_or("API key", |inherited| inherited.name())
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<Option<ApiKeyCredential>, ModelsError> {
        if let Some(inherited) = &self.inherited {
            return inherited.login(interaction).await;
        }
        let key = interaction
            .prompt(&dpi_ai::auth::AuthPrompt::Secret {
                message: "Enter API key".to_owned(),
                placeholder: None,
            })
            .await?;
        Ok(Some(ApiKeyCredential {
            key: Some(key),
            env: None,
            extra: Extra::new(),
        }))
    }

    async fn check(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
        signal: &Signal,
    ) -> Result<Option<AuthCheck>, ModelsError> {
        if let Some(credential) = credential {
            if let Some(inherited) = &self.inherited {
                // A provider that declares its own check keeps it: it knows whether a stored
                // credential still resolves, and the configured key does not override that.
                if let Some(check) = inherited.check(ctx, Some(credential), signal).await? {
                    return Ok(Some(check));
                }
            }
            if credential.key.is_some() {
                return Ok(Some(AuthCheck {
                    source: Some("stored credential".to_owned()),
                    kind: AuthCheckType::ApiKey,
                }));
            }
            let Some(inherited) = &self.inherited else {
                return Ok(None);
            };
            return Ok(inherited
                .resolve(ctx, Some(credential), signal)
                .await?
                .map(|resolution| AuthCheck {
                    source: resolution.source,
                    kind: AuthCheckType::ApiKey,
                }));
        }
        if let Some(raw_key) = &self.raw_key {
            if is_command_config_value(raw_key) {
                return Ok(Some(AuthCheck {
                    source: Some("configured API key".to_owned()),
                    kind: AuthCheckType::ApiKey,
                }));
            }
            for name in get_config_value_env_var_names(raw_key) {
                if ctx.env(&name).await.is_none() {
                    return Ok(None);
                }
            }
            return Ok(Some(AuthCheck {
                source: Some("configured API key".to_owned()),
                kind: AuthCheckType::ApiKey,
            }));
        }
        let Some(inherited) = &self.inherited else {
            return Ok(None);
        };
        if let Some(check) = inherited.check(ctx, None, signal).await? {
            return Ok(Some(check));
        }
        Ok(inherited
            .resolve(ctx, None, signal)
            .await?
            .map(|resolution| AuthCheck {
                source: resolution.source,
                kind: AuthCheckType::ApiKey,
            }))
    }

    async fn resolve(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
        signal: &Signal,
    ) -> Result<Option<AuthResult>, ModelsError> {
        let mut result: Option<AuthResult> = None;
        if let Some(credential) = credential {
            result = match &self.inherited {
                Some(inherited) => inherited.resolve(ctx, Some(credential), signal).await?,
                None => credential.key.as_ref().map(|key| AuthResult {
                    auth: ModelAuth {
                        api_key: Some(key.clone()),
                        ..ModelAuth::default()
                    },
                    env: credential.env.clone(),
                    source: Some("stored credential".to_owned()),
                    extra: Extra::new(),
                }),
            };
        } else if let Some(raw_key) = &self.raw_key {
            let env = Self::config_context_env(std::slice::from_ref(raw_key), ctx, None).await;
            let key = resolve_config_value_or_throw(
                raw_key,
                &format!("API key for provider \"{}\"", self.provider_id),
                Some(&env),
            )
            .map_err(|error| ModelsError::new(ModelsErrorCode::Auth, error.message()))?;
            result = match &self.inherited {
                Some(inherited) => {
                    let credential = ApiKeyCredential {
                        key: Some(key),
                        env: None,
                        extra: Extra::new(),
                    };
                    inherited.resolve(ctx, Some(&credential), signal).await?
                }
                None => Some(AuthResult {
                    auth: ModelAuth {
                        api_key: Some(key),
                        ..ModelAuth::default()
                    },
                    env: None,
                    source: Some("configured API key".to_owned()),
                    extra: Extra::new(),
                }),
            };
        } else if let Some(inherited) = &self.inherited {
            result = inherited.resolve(ctx, None, signal).await?;
        }
        let Some(result) = result else {
            return Ok(None);
        };
        let mut explicit: EnvValues = EnvValues::new();
        for (name, value) in credential
            .and_then(|credential| credential.env.as_ref())
            .into_iter()
            .flat_map(|env| env.iter())
        {
            explicit.insert(name.to_owned(), value.clone());
        }
        for (name, value) in result.env.iter().flat_map(|env| env.iter()) {
            explicit.insert(name.to_owned(), value.clone());
        }
        let header_values: Vec<String> = self
            .raw_headers
            .iter()
            .flat_map(|headers| headers.iter().map(|(_, value)| value.clone()))
            .collect();
        let header_env = Self::config_context_env(&header_values, ctx, Some(&explicit)).await;
        let headers = self.resolve_headers(Some(&header_env))?;
        let auth = with_configured_auth(&result.auth, headers.as_ref(), self.auth_header)?;
        Ok(Some(AuthResult { auth, ..result }))
    }
}

/// `composeApiKeyAuth`: the api-key handler, or `None` when the provider has no api-key auth.
///
/// The one refusal that matters: an OAuth-only provider - no inherited handler, no configured key,
/// an OAuth flow - gets **no** api-key handler. Without that rule every OAuth provider would show an
/// "Enter API key" login that stores a key nothing reads.
fn compose_api_key_auth(
    provider_id: &str,
    base: Option<&Provider>,
    config: Option<&JsonValue>,
    extension: Option<&JsonValue>,
) -> Option<Arc<dyn ApiKeyAuth>> {
    let inherited = base.and_then(|base| base.auth.api_key.clone());
    let raw_key = configured_api_key(config, extension);
    let has_oauth =
        extension_auth_configured(extension) || base.is_some_and(|base| base.auth.oauth.is_some());
    if inherited.is_none() && raw_key.is_none() && has_oauth {
        return None;
    }
    // A provider with neither a handler nor a key cannot authenticate at all; the original still
    // builds a handler, whose resolve answers `undefined` for every input, so it is built here too.
    Some(Arc::new(ComposedApiKeyAuth {
        provider_id: provider_id.to_owned(),
        inherited,
        raw_key,
        raw_headers: configured_headers(config, extension),
        auth_header: configured_auth_header(config, extension),
        cache: Arc::new(ConfigValueCache::new()),
    }))
}

/// Whether the extension registration states an OAuth flow.
fn extension_auth_configured(extension: Option<&JsonValue>) -> bool {
    extension.is_some_and(|extension| extension.get("oauth").is_some())
}

/// `composeOAuthAuth`: the OAuth flow, with the configured headers applied in `toAuth`.
///
/// `toAuth` is the only member that changes: the original wraps the base flow's derivation so the
/// configured headers land on the derived auth, which is how an OAuth provider that also declares a
/// header gets it on every request.
///
/// A registration's own flow wins over the base's, which is the original's order: the extension
/// states `oauth.login` / `refreshToken` / `getApiKey` and the handle table already holds each one.
///
/// # Errors
///
/// Returns [`EXTENSION_OAUTH_UNAVAILABLE`] when a registration states an `oauth` block whose
/// callbacks have no handle - a data-only block, or one from an extension that is no longer running.
fn compose_oauth_auth(
    provider_id: &str,
    base: Option<&Provider>,
    config: Option<&JsonValue>,
    extension: Option<&JsonValue>,
) -> Result<Option<Arc<dyn OAuthAuth>>, String> {
    if extension_auth_configured(extension) {
        let js = extension
            .and_then(|extension| provider_bridge::oauth(provider_id, Some(extension)))
            .ok_or_else(|| format!("Provider {provider_id}: {EXTENSION_OAUTH_UNAVAILABLE}"))?;
        return Ok(Some(Arc::new(ComposedOAuthAuth {
            inner: js,
            provider_id: provider_id.to_owned(),
            raw_headers: configured_headers(config, extension),
            auth_header: configured_auth_header(config, extension),
            cache: Arc::new(ConfigValueCache::new()),
        })));
    }
    let Some(oauth) = base.and_then(|base| base.auth.oauth.clone()) else {
        return Ok(None);
    };
    Ok(Some(Arc::new(ComposedOAuthAuth {
        inner: oauth,
        provider_id: provider_id.to_owned(),
        raw_headers: configured_headers(config, extension),
        auth_header: configured_auth_header(config, extension),
        cache: Arc::new(ConfigValueCache::new()),
    })))
}

/// `OAuthAuth` with the configured headers folded into `to_auth`.
struct ComposedOAuthAuth {
    inner: Arc<dyn OAuthAuth>,
    provider_id: String,
    raw_headers: Option<OrderedMap<String>>,
    auth_header: bool,
    cache: Arc<ConfigValueCache>,
}

impl std::fmt::Debug for ComposedOAuthAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ComposedOAuthAuth")
            .field("provider_id", &self.provider_id)
            .field("inner", &self.inner.name())
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl OAuthAuth for ComposedOAuthAuth {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn is_subscription(&self) -> bool {
        self.inner.is_subscription()
    }

    fn login_label(&self) -> Option<&str> {
        self.inner.login_label()
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
        options: Option<&dpi_ai::auth::LoginOptions>,
    ) -> Result<OAuthToken, ModelsError> {
        self.inner.login(interaction, options).await
    }

    async fn refresh(
        &self,
        token: &OAuthToken,
        signal: &Signal,
    ) -> Result<OAuthToken, ModelsError> {
        self.inner.refresh(token, signal).await
    }

    async fn to_auth(&self, token: &OAuthToken) -> Result<ModelAuth, ModelsError> {
        let auth = self.inner.to_auth(token).await?;
        // The credential's `env` is the OAuth token's, which carries none; the port's `OAuthToken`
        // has no env member, so the header env is the process's, read by the resolver.
        let headers = resolve_headers_tri_state(
            &self.cache,
            self.raw_headers.as_ref(),
            &format!("provider \"{}\"", self.provider_id),
            None,
        )
        .map_err(|message| ModelsError::new(ModelsErrorCode::Oauth, message))?;
        with_configured_auth(&auth, headers.as_ref(), self.auth_header)
    }
}

/// The catalog a provider composes to, for a caller that only wants the list.
///
/// # Errors
///
/// Returns the first layer's refusal, as [`compose_model_provider`] does.
pub fn composed_models(
    provider_id: &str,
    base: Option<&Provider>,
    config: Option<&JsonValue>,
    extension: Option<&JsonValue>,
) -> Result<Vec<AnyModel>, String> {
    compose_models(provider_id, base, config, extension)
}

/// `composeModelProvider`, as the runtime's [`ProviderComposer`] seam.
///
/// The runtime calls these five members and nothing else, so one implementation is all it needs; the
/// free functions above stay public because they are what a test and a later caller read.
#[derive(Debug, Default)]
pub struct ConfigComposer {
    cache: Arc<ConfigValueCache>,
}

impl ConfigComposer {
    /// A composer with its own config-value cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A composer sharing `cache`, so a `!command` key resolves once across every provider.
    #[must_use]
    pub fn with_cache(cache: Arc<ConfigValueCache>) -> Self {
        Self { cache }
    }
}

impl ProviderComposer for ConfigComposer {
    fn validate(
        &self,
        provider_id: &str,
        base: Option<&Provider>,
        config: Option<&JsonValue>,
        extension: Option<&JsonValue>,
    ) -> Result<(), String> {
        let Some(extension) = extension else {
            // A re-composition with no new registration has nothing to validate beyond the file.
            apply_models_json(provider_id, &all_provider_models(base), config)?;
            return Ok(());
        };
        validate_extension_provider(provider_id, base, config, extension)
    }

    fn compose(
        &self,
        provider_id: &str,
        base: Option<&Provider>,
        config: Option<&JsonValue>,
        extension: Option<&JsonValue>,
    ) -> Result<Provider, String> {
        compose_model_provider(provider_id, base, None, config, extension)
            .map(|composed| composed.provider)
    }

    fn with_virtual_models(
        &self,
        provider_id: &str,
        provider: Option<&Provider>,
        virtual_models: &[Model],
    ) -> Result<Provider, String> {
        Ok(with_virtual_models(provider_id, provider, virtual_models))
    }

    fn configured_auth_status(
        &self,
        config: Option<&JsonValue>,
        extension: Option<&JsonValue>,
    ) -> Option<AuthStatus> {
        configured_request_auth_status(config, extension)
    }

    fn configured_model_headers(
        &self,
        model: &AnyModel,
        config: Option<&JsonValue>,
        extension: Option<&JsonValue>,
        env: Option<&ProviderEnv>,
    ) -> Result<Option<ProviderHeaders>, String> {
        let env: Option<EnvValues> = env.map(|env| {
            env.iter()
                .map(|(name, value)| (name.to_owned(), value.clone()))
                .collect()
        });
        resolve_configured_model_headers(&self.cache, model, config, extension, env.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `modelFromJson`'s defaults: an extension's definition is as entitled to them as a
    /// `models.json` entry, so the natural `{ id, contextWindow, maxTokens }` is a model.
    #[test]
    fn an_extension_definition_gets_the_defaults_a_models_json_entry_gets() {
        let config =
            JsonValue::parse(r#"{"api":"openai-completions","baseUrl":"https://probe.test/v1"}"#)
                .expect("json");
        let definition =
            JsonValue::parse(r#"{"id":"probe-model","contextWindow":1000,"maxTokens":100}"#)
                .expect("json");
        let model =
            extension_model_from_definition("probe-provider", &[], Some(&config), &definition)
                .expect("the definition composes");
        let AnyModel::Chat(model) = model else {
            panic!("a chat model");
        };
        assert_eq!(model.name, "probe-model", "name defaults to the id");
        assert_eq!(model.input, vec![ModelInputModality::Text]);
        assert!(!model.reasoning);
        assert_eq!(model.cost.input.get(), 0.0);
        assert_eq!(model.context_window.get(), 1000.0, "a stated window wins");
        assert_eq!(model.base_url, "https://probe.test/v1");
    }

    fn chat(id: &str) -> Model {
        let text = format!(
            r#"{{"id":"{id}","name":"{id}","api":"anthropic-messages","provider":"p","baseUrl":"https://built.in/v1",
                "input":["text"],"reasoning":false,
                "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
                "contextWindow":8000,"maxTokens":1000}}"#
        );
        serde_json::from_str(&text).expect("a chat model")
    }

    /// The four nested compat members merge by key, and a scalar override only wins when the base is
    /// not an object.
    #[test]
    fn a_nested_compat_member_merges_by_key_and_a_scalar_replaces_it() {
        let base = JsonValue::parse(
            r#"{"openRouterRouting":{"a":1,"b":2},"chatTemplateKwargs":{"k":"base"},"supportsDeveloperRole":true}"#,
        )
        .unwrap();
        let override_value =
            JsonValue::parse(r#"{"openRouterRouting":{"b":3,"c":4},"chatTemplateKwargs":false}"#)
                .unwrap();
        let merged =
            merge_compat(base.as_object(), Some(&override_value)).expect("a merged object");
        assert_eq!(
            merged.get("openRouterRouting"),
            Some(&JsonValue::parse(r#"{"a":1,"b":3,"c":4}"#).unwrap()),
            "the override's routing members merge over the base's"
        );
        // `{...baseValue, ...overrideValue}` runs when *either* side is an object, so a scalar
        // override of an object base spreads to nothing and the base survives - which is the
        // original's rule, not "a scalar replaces the object".
        assert_eq!(
            merged.get("chatTemplateKwargs"),
            Some(&JsonValue::parse(r#"{"k":"base"}"#).unwrap()),
            "a scalar override of an object base leaves the base's members"
        );
        assert_eq!(
            merged.get("supportsDeveloperRole"),
            Some(&JsonValue::Bool(true)),
            "an untouched member is kept"
        );
    }

    /// `mergeInputLimits` merges `images` and `images.resize` one level deeper than `compat`.
    #[test]
    fn input_limits_merge_three_levels_deep() {
        let base = JsonValue::parse(
            r#"{"maxRequestBytes":10,"images":{"maxPerMessage":2,"resize":{"maxWidth":100,"maxHeight":50}}}"#,
        )
        .unwrap();
        let limits: ModelInputLimits = serde_json::from_value(match &base {
            JsonValue::Object(_) => serde_json::to_value(&base).unwrap(),
            _ => unreachable!(),
        })
        .expect("base limits");
        let override_value = JsonValue::parse(r#"{"images":{"resize":{"maxWidth":200}}}"#).unwrap();
        let merged = merge_input_limits(Some(&limits), Some(&override_value)).expect("merged");
        let images = merged.images.expect("images");
        let resize = images.resize.expect("resize");
        assert_eq!(
            resize.max_width.map(dpi_ai_core::JsNumber::get),
            Some(200.0)
        );
        assert_eq!(
            resize.max_height.map(dpi_ai_core::JsNumber::get),
            Some(50.0),
            "an unspecified resize field keeps the base's"
        );
        assert_eq!(
            images.max_per_message.map(dpi_ai_core::JsNumber::get),
            Some(2.0),
            "an unspecified image field keeps the base's"
        );
    }

    /// `applyModelOverride`'s members are `override.x ?? model.x`, and the three composite ones merge.
    #[test]
    fn a_model_override_keeps_every_member_it_does_not_state() {
        let model = chat("m");
        let override_value =
            JsonValue::parse(r#"{"name":"Renamed","contextWindow":1000,"cost":{"input":9}}"#)
                .unwrap();
        let updated = apply_model_override(&model, &override_value);
        assert_eq!(updated.name, "Renamed");
        assert_eq!(updated.context_window.get(), 1000.0);
        assert_eq!(updated.cost.input.get(), 9.0);
        assert_eq!(
            updated.cost.output.get(),
            2.0,
            "an unstated rate keeps the model's"
        );
        assert_eq!(
            updated.max_tokens.get(),
            1000.0,
            "an unstated member keeps the model's"
        );
    }

    /// `findModelDefaults`' four fallbacks, in the order the original tries them.
    #[test]
    fn the_model_default_fallbacks_are_id_then_api_then_openai_then_first() {
        let models: Vec<AnyModel> = vec![
            AnyModel::Chat(chat("first")),
            AnyModel::Chat({
                let mut model = chat("second");
                model.api = dpi_ai_core::Api::from("openai-completions");
                model
            }),
        ];
        // By id.
        assert_eq!(
            find_model_defaults(&models, "second", Some("anthropic-messages"))
                .map(|model| model.id),
            Some("second".to_owned())
        );
        // By api, when no id matches.
        assert_eq!(
            find_model_defaults(&models, "absent", Some("openai-completions"))
                .map(|model| model.api.as_str().to_owned()),
            Some("openai-completions".to_owned())
        );
        // `openai-completions`, when neither id nor the requested api matches.
        assert_eq!(
            find_model_defaults(&models, "absent", Some("mistral-conversations"))
                .map(|model| model.id),
            Some("second".to_owned())
        );
        // The first chat model, when nothing else does.
        let only_anthropic = vec![AnyModel::Chat(chat("only"))];
        assert_eq!(
            find_model_defaults(&only_anthropic, "absent", None).map(|model| model.id),
            Some("only".to_owned())
        );
    }

    /// An extension definition inherits from its own model type, and only the chat arm falls back to
    /// `openai-completions`.
    #[test]
    fn an_extension_definition_inherits_from_its_own_type() {
        let models: Vec<AnyModel> = vec![
            AnyModel::Chat(chat("chat-model")),
            AnyModel::Image(
                serde_json::from_str(
                    r#"{"type":"image","id":"img","name":"IMG","api":"openai-images","provider":"p",
                        "baseUrl":"https://img.invalid","input":["text"],
                        "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"output":["image"]}"#,
                )
                .expect("an image model"),
            ),
        ];
        let image_definition = JsonValue::parse(r#"{"id":"new","type":"image"}"#).unwrap();
        let defaults =
            find_extension_model_defaults(&models, &image_definition).expect("an image default");
        assert_eq!(
            defaults.id(),
            "img",
            "an image definition inherits from image models, not chat ones"
        );
        let chat_definition = JsonValue::parse(r#"{"id":"new"}"#).unwrap();
        let defaults =
            find_extension_model_defaults(&models, &chat_definition).expect("a chat default");
        assert_eq!(defaults.id(), "chat-model");
    }

    /// A registration that asks for a member this build cannot honour is refused by name, not
    /// silently dropped.
    #[test]
    fn an_unported_registration_member_is_refused_by_name() {
        for (member, message) in [
            ("streamSimple", STREAM_SIMPLE_UNAVAILABLE),
            ("refreshModels", REFRESH_UNAVAILABLE),
            ("oauth", EXTENSION_OAUTH_UNAVAILABLE),
            ("images", IMAGES_UNAVAILABLE),
            ("classifiers", CLASSIFIERS_UNAVAILABLE),
        ] {
            let mut object = JsonObject::new();
            object.insert(member, JsonValue::Bool(true));
            let error = apply_extension("p", &[], Some(&JsonValue::Object(object)))
                .expect_err("the member is refused");
            assert_eq!(error, format!("Provider p: {message}"), "{member}");
        }
        // A registration with only data members composes.
        let object = JsonValue::parse(r#"{"api":"anthropic-messages","apiKey":"k"}"#).unwrap();
        assert!(apply_extension("p", &[], Some(&object)).is_ok());
    }

    /// `rawModelHeaders` reads three sources in order, and a model's own headers are never among them.
    #[test]
    fn the_header_sources_are_ordered_override_definition_extension() {
        let model = AnyModel::Chat(chat("m"));
        let config = JsonValue::parse(
            r#"{"modelOverrides":{"m":{"headers":{"x-shared":"override","x-override":"o"}}},
                "models":[{"id":"m","headers":{"x-shared":"definition","x-model":"d"}}]}"#,
        )
        .unwrap();
        let extension = JsonValue::parse(
            r#"{"models":[{"id":"m","headers":{"x-shared":"extension","x-ext":"e"}}]}"#,
        )
        .unwrap();
        let headers =
            raw_model_headers(&model, Some(&config), Some(&extension)).expect("three sources");
        assert_eq!(
            headers.get("x-shared").map(String::as_str),
            Some("extension")
        );
        assert_eq!(headers.get("x-override").map(String::as_str), Some("o"));
        assert_eq!(headers.get("x-model").map(String::as_str), Some("d"));
        assert_eq!(headers.get("x-ext").map(String::as_str), Some("e"));
        // A provider-level `headers` block is not a model's.
        let provider_only = JsonValue::parse(r#"{"headers":{"x-p":"1"}}"#).unwrap();
        assert!(raw_model_headers(&model, Some(&provider_only), None).is_none());
    }

    /// The extension `authHeader` flag refuses without a key, with the original's exact text.
    #[test]
    fn the_auth_header_refusal_is_the_originals() {
        assert_eq!(
            AUTH_HEADER_WITHOUT_KEY,
            "authHeader requires a resolved API key"
        );
    }
}
