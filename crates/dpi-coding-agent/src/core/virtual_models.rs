// Virtual models: catalog entries that route each request to a physical model.
//
// A virtual model is a model the user selects that never reaches a provider. The selection
// (`model_change`, `agent.state.model`, `ctx.model`) may name one; everything below the routing step
// sees only physical models, because those are what stream and what an assistant message records.
//
// The module is three separate concerns, and each is here because a caller can observe it:
//
//   * **The catalog entry** (`createVirtualModel`): an id, a level map derived from the levels it
//     offers, and `api: "pi-virtual"`. Zero cost and a zero context window, because the limits shown
//     before the first response come from the physical model that answers.
//   * **The branch readers** (`getBranchSelection`, `getVirtualModelState`, `findLatestResponse`):
//     what a session's own entries say the selection is. A virtual `model_change` holds until the
//     next `model_change`, because the responses in between name the physical models it routed to -
//     without that rule a resumed session would silently fall back to the last physical model.
//   * **The composition** (`withVirtualModels`): a virtual model hides a physical **chat** model of
//     the same id, and a provider with no physical models becomes one that lists only the virtual
//     ones. A virtual model's stream fails until it is routed, which is the refusal that keeps an
//     unrouted request from reaching a provider with the wrong api.
//
// ## Deviations
//
//   * **The router may not be async.** The original's `ModelDefinition.route` may return a promise.
//     `ModelRuntime` (where the router is stored) takes a synchronous one, and making it async would
//     change every caller that already routes synchronously; a router that must wait has to do so
//     before it is registered. `ModelRuntime::resolve_model` reports this in its own docs.
//   * **The three `filter` members are absent from the composed provider.** `Provider` in this crate
//     carries a model list and api implementations; `filter_models`/`filter_all_models` are a
//     catalog policy on `dpi_ai::provider_catalog::CatalogEntry`, which `ModelRuntime` does not build.
//     The rules `withVirtualModels` applies to them - physical models filtered first, then every
//     virtual model appended unfiltered - are stated as [`filter_models`] and [`filter_all_models`]
//     so a caller that does hold a filter applies the same rule.
//   * **`findLatestResponse` takes the conversation's messages, typed.** `AgentMessage` here is
//     `dpi-agent`'s two-arm union; the assistant arm is what the original reads, and a custom message
//     has no `stopReason`, so it is skipped.

use std::sync::Arc;

use dpi_agent::AgentMessage;
use dpi_ai::auth::{ApiKeyAuth, EnvApiKeyAuth, ProviderAuth};
use dpi_ai::lazy::setup_error_message;
use dpi_ai::provider_registry::{
    ApiImplementations, CreateProviderOptions, Provider, ProviderStreams, StreamMember,
};
use dpi_ai_core::context::TranscriptContext;
use dpi_ai_core::stream::{AssistantMessageEventStream, StreamTiming};
use dpi_ai_core::{
    AnyModel, AssistantMessage, JsonValue, Model, ModelInputModality, ModelThinkingLevel,
    ModelType, ProviderId, StopReason, ThinkingLevelMap,
};

use crate::core::agent_session::seams::SessionEntry;
use crate::core::model_runtime::VIRTUAL_MODEL_API;

/// `VIRTUAL_MODEL_STATE_ENTRY`: the custom entry type that stores router state on a branch.
pub const VIRTUAL_MODEL_STATE_ENTRY: &str = "dpi.virtual-model-state";

/// A provider's credential-specific filter over its catalog, `filterModels`/`filterAllModels`.
pub type CatalogFilter = dyn Fn(&[AnyModel]) -> Vec<AnyModel>;

/// The levels a model may offer, in the order a level map lists them.
///
/// `createVirtualModel` iterates exactly this list to build the map, so its order decides which
/// levels appear - and a level this list omits can never be offered.
pub const THINKING_LEVELS: [ModelThinkingLevel; 7] = [
    ModelThinkingLevel::Off,
    ModelThinkingLevel::Minimal,
    ModelThinkingLevel::Low,
    ModelThinkingLevel::Medium,
    ModelThinkingLevel::High,
    ModelThinkingLevel::Xhigh,
    ModelThinkingLevel::Max,
];

/// The levels a virtual model offers when its definition names none, `["off"]`.
pub const DEFAULT_THINKING_LEVELS: [ModelThinkingLevel; 1] = [ModelThinkingLevel::Off];

/// The input modalities a virtual model accepts when its definition names none.
pub const DEFAULT_INPUT: [ModelInputModality; 2] =
    [ModelInputModality::Text, ModelInputModality::Image];

/// `VirtualModelStateData`: the data of a `dpi.virtual-model-state` entry.
#[derive(Clone, Debug, PartialEq)]
pub struct VirtualModelStateData {
    /// The provider the state belongs to.
    pub provider: String,
    /// The virtual model's id.
    pub model_id: String,
    /// Whatever the router returned. JSON, because it is written to a session file.
    pub state: JsonValue,
}

impl VirtualModelStateData {
    /// The entry's data as the JSON a session stores.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut object = dpi_ai_core::json::JsonObject::new();
        object.insert("provider", JsonValue::from(self.provider.clone()));
        object.insert("modelId", JsonValue::from(self.model_id.clone()));
        object.insert("state", self.state.clone());
        JsonValue::Object(object)
    }

    /// Reads the entry's data, or `None` when it does not name a provider and an id.
    #[must_use]
    pub fn from_json(value: &JsonValue) -> Option<Self> {
        let object = value.as_object()?;
        Some(Self {
            provider: object.get("provider")?.as_str()?.to_owned(),
            model_id: object.get("modelId")?.as_str()?.to_owned(),
            state: object.get("state").cloned().unwrap_or(JsonValue::Null),
        })
    }
}

/// `VirtualModelDefinition`: what a caller states about a virtual model.
///
/// The `route` member is separate because it is a function, not data; [`VirtualModelRegistration`]
/// is the two together.
#[derive(Clone, Debug, PartialEq)]
pub struct VirtualModelDefinition {
    /// The provider the model is listed under. May be a provider with physical models.
    pub provider: String,
    /// The model id. Must not be a physical model's id for that provider.
    pub id: String,
    /// The display name.
    pub name: String,
    /// The levels offered for selection. Defaults to `["off"]`.
    pub thinking_levels: Option<Vec<ModelThinkingLevel>>,
    /// The context window shown before the first response. Unset is unknown, which is `0`.
    pub context_window: Option<f64>,
    /// The output cap shown before the first response. Unset is unknown, which is `0`.
    pub max_tokens: Option<f64>,
    /// The input modalities accepted for selection.
    pub input: Option<Vec<ModelInputModality>>,
}

impl VirtualModelDefinition {
    /// A definition with only the three required members.
    #[must_use]
    pub fn new(provider: &str, id: &str, name: &str) -> Self {
        Self {
            provider: provider.to_owned(),
            id: id.to_owned(),
            name: name.to_owned(),
            thinking_levels: None,
            context_window: None,
            max_tokens: None,
            input: None,
        }
    }

    /// The levels this definition offers, which is what decides the level map and `reasoning`.
    #[must_use]
    pub fn levels(&self) -> Vec<ModelThinkingLevel> {
        self.thinking_levels
            .clone()
            .unwrap_or_else(|| DEFAULT_THINKING_LEVELS.to_vec())
    }
}

/// `isVirtualModel`: whether a model is a virtual catalog entry.
///
/// The test is on `api` alone, as the original's is: a model that names `pi-virtual` is unroutable
/// whatever its id, which is what makes routing a property of the api rather than of a list.
#[must_use]
pub fn is_virtual_model(model: &Model) -> bool {
    model.api.as_str() == VIRTUAL_MODEL_API
}

/// `findLatestResponse`: the last successful assistant message.
///
/// A failed or aborted response is skipped. Its model names the one that *failed*, and a router that
/// treated it as "previous" would keep choosing a broken route.
#[must_use]
pub fn find_latest_response(messages: &[AgentMessage]) -> Option<AssistantMessage> {
    for message in messages.iter().rev() {
        let AgentMessage::Llm(dpi_ai_core::Message::Assistant(assistant)) = message else {
            continue;
        };
        if !matches!(
            assistant.stop_reason,
            StopReason::Error | StopReason::Aborted
        ) {
            return Some(assistant.clone());
        }
    }
    None
}

/// One entry of a session branch, in the members these readers need.
///
/// The session layer's [`SessionEntry`] view carries no custom entry's data - it names the kind so a
/// diagnostic can report it - and `getVirtualModelState` needs the data a `dpi.virtual-model-state`
/// entry holds. Rather than widen that view for one reader, this module states the branch it reads:
/// the three variants below. A store converts its own entries with
/// [`VirtualEntry::from_session_entry`], and an entry whose kind is not modelled here converts to
/// `None`, which the readers then skip exactly as the original skips an entry it does not read.
#[derive(Clone, Debug, PartialEq)]
pub enum VirtualEntry {
    /// A transcript message.
    Message {
        /// The message. Boxed because it is six times the size of the next-largest variant.
        message: Box<AgentMessage>,
    },
    /// The model was changed.
    ModelChange {
        /// The provider that was recorded.
        provider: String,
        /// The model id that was recorded.
        model_id: String,
    },
    /// An extension's own data entry, which is where the router state lives.
    Custom {
        /// The entry's custom type, e.g. [`VIRTUAL_MODEL_STATE_ENTRY`].
        custom_type: String,
        /// The entry's data, as the file stored it.
        data: Option<VirtualModelStateData>,
    },
}

impl VirtualEntry {
    /// The session layer's view of one entry, given that entry's stored data.
    ///
    /// A `model_change`, a message, and a `dpi.virtual-model-state` entry are the three the readers
    /// below use. Anything else is `None`, which is how the original's `continue` skips it.
    #[must_use]
    pub fn from_session_entry(
        entry: &SessionEntry,
        data: Option<VirtualModelStateData>,
    ) -> Option<Self> {
        match entry {
            SessionEntry::Message { message, .. } => Some(VirtualEntry::Message {
                message: Box::new(message.clone()),
            }),
            SessionEntry::ModelChange {
                provider, model_id, ..
            } => Some(VirtualEntry::ModelChange {
                provider: provider.clone(),
                model_id: model_id.clone(),
            }),
            SessionEntry::Other { kind, .. } if kind == VIRTUAL_MODEL_STATE_ENTRY => {
                Some(VirtualEntry::Custom {
                    custom_type: kind.clone(),
                    data,
                })
            }
            _ => None,
        }
    }
}

/// `getBranchSelection`: the model a session branch says is selected.
///
/// The rule, in the original's order: walk back, and the first `model_change` wins - a virtual one
/// included, which is why a routed conversation resumes on the virtual model rather than on the last
/// physical model that answered. The first physical assistant response stops the walk, *unless* the
/// last `model_change` before it named a virtual model that is still registered, in which case that
/// `model_change` wins. An unregistered virtual model does not hold, so a resumed session whose
/// extension is gone falls back to the physical model that answered last.
///
/// A response that is itself virtual does not stop the walk: a failed routing leaves the virtual
/// model on the message, and reading it as "previous" would keep a router on the failed route.
#[must_use]
pub fn get_branch_selection(
    branch: &[VirtualEntry],
    get_model: &dyn Fn(&str, &str) -> Option<Model>,
) -> Option<(String, String)> {
    for index in (0..branch.len()).rev() {
        match &branch[index] {
            VirtualEntry::ModelChange {
                provider, model_id, ..
            } => {
                return Some((provider.clone(), model_id.clone()));
            }
            VirtualEntry::Message { message } => {
                let AgentMessage::Llm(dpi_ai_core::Message::Assistant(assistant)) = &**message
                else {
                    continue;
                };
                if assistant.api.as_str() == VIRTUAL_MODEL_API {
                    continue;
                }
                let response = (
                    assistant.provider.as_str().to_owned(),
                    assistant.model.clone(),
                );
                return match find_last_model_change(branch, index) {
                    Some(change)
                        if get_model(&change.0, &change.1)
                            .is_some_and(|model| is_virtual_model(&model)) =>
                    {
                        Some(change)
                    }
                    _ => Some(response),
                };
            }
            VirtualEntry::Custom { .. } => {}
        }
    }
    None
}

/// `findLastModelChange`: the last `model_change` strictly before `before`.
fn find_last_model_change(branch: &[VirtualEntry], before: usize) -> Option<(String, String)> {
    for index in (0..before).rev() {
        if let VirtualEntry::ModelChange {
            provider, model_id, ..
        } = &branch[index]
        {
            return Some((provider.clone(), model_id.clone()));
        }
    }
    None
}

/// `getVirtualModelState`: the router state a branch stores for one virtual model.
///
/// The last entry wins, which is what lets a router advance and a resume pick up where it stopped.
/// An entry whose data does not name this provider and id is skipped rather than ending the search,
/// which is the original's `continue`.
#[must_use]
pub fn get_virtual_model_state(
    branch: &[VirtualEntry],
    provider: &str,
    model_id: &str,
) -> Option<JsonValue> {
    for entry in branch.iter().rev() {
        let VirtualEntry::Custom { custom_type, data } = entry else {
            continue;
        };
        if custom_type != VIRTUAL_MODEL_STATE_ENTRY {
            continue;
        }
        let Some(state) = data else {
            continue;
        };
        if state.provider == provider && state.model_id == model_id {
            return Some(state.state.clone());
        }
    }
    None
}

/// `createVirtualModel`: the catalog entry a virtual model lists as.
///
/// Every level in [`THINKING_LEVELS`] gets an entry: the level's own name when the definition offers
/// it, `null` when it does not. `null` hides the level, which is the distinction the map exists for -
/// so a virtual model with only `["off"]` offers no reasoning at all.
#[must_use]
pub fn create_virtual_model(definition: &VirtualModelDefinition) -> Model {
    let levels = definition.levels();
    let mut thinking_level_map = ThinkingLevelMap::default();
    for level in THINKING_LEVELS {
        let offered = levels.contains(&level);
        set_thinking_level(
            &mut thinking_level_map,
            level,
            Some(offered.then(|| level_name(level).to_owned())),
        );
    }
    Model {
        model_type: None,
        id: definition.id.clone(),
        name: definition.name.clone(),
        api: dpi_ai_core::Api::from(VIRTUAL_MODEL_API),
        provider: ProviderId::from(definition.provider.as_str()),
        base_url: String::new(),
        reasoning: levels.iter().any(|level| *level != ModelThinkingLevel::Off),
        thinking_level_map: Some(thinking_level_map),
        input: definition
            .input
            .clone()
            .unwrap_or_else(|| DEFAULT_INPUT.to_vec()),
        cost: dpi_ai_core::ModelCost::default(),
        context_window: dpi_ai_core::JsNumber::new(definition.context_window.unwrap_or(0.0)),
        max_tokens: dpi_ai_core::JsNumber::new(definition.max_tokens.unwrap_or(0.0)),
        input_limits: None,
        headers: None,
        prompt_cache: None,
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        compat: None,
        extra: dpi_ai_core::Extra::new(),
    }
}

/// The wire spelling of a level, which is what a level map holds.
#[must_use]
pub fn level_name(level: ModelThinkingLevel) -> &'static str {
    match level {
        ModelThinkingLevel::Off => "off",
        ModelThinkingLevel::Minimal => "minimal",
        ModelThinkingLevel::Low => "low",
        ModelThinkingLevel::Medium => "medium",
        ModelThinkingLevel::High => "high",
        ModelThinkingLevel::Xhigh => "xhigh",
        ModelThinkingLevel::Max => "max",
    }
}

/// Sets one member of a level map, because the map's members are fields rather than a map.
fn set_thinking_level(
    map: &mut ThinkingLevelMap,
    level: ModelThinkingLevel,
    value: Option<Option<String>>,
) {
    match level {
        ModelThinkingLevel::Off => map.off = value,
        ModelThinkingLevel::Minimal => map.minimal = value,
        ModelThinkingLevel::Low => map.low = value,
        ModelThinkingLevel::Medium => map.medium = value,
        ModelThinkingLevel::High => map.high = value,
        ModelThinkingLevel::Xhigh => map.xhigh = value,
        ModelThinkingLevel::Max => map.max = value,
    }
}

/// `unroutedStream`: a stream that reports the model was never routed.
///
/// The message is the original's, and it is an `error` stop rather than a thrown exception because
/// the caller already holds a stream by the time a provider would dispatch.
#[must_use]
pub fn unrouted_stream(model: &Model) -> AssistantMessageEventStream {
    let message = format!(
        "Virtual model {}/{} must be routed before streaming",
        model.provider.as_str(),
        model.id
    );
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
    sender.end(Some(setup_error_message(
        model.api.clone(),
        model.provider.clone(),
        model.id.clone(),
        StopReason::Error,
        message,
        0.0,
    )));
    stream
}

/// The two stream members every virtual-only provider shares.
fn unrouted_streams() -> ProviderStreams {
    let member: StreamMember =
        Arc::new(|model: &Model, _: &TranscriptContext, _| unrouted_stream(model));
    ProviderStreams {
        stream: Arc::clone(&member),
        stream_simple: member,
    }
}

/// `withVirtualModels`: a provider's catalog with the virtual models added.
///
/// Two rules, both stated above: a virtual model hides a physical **chat** model with the same id (a
/// catalog refresh can add one after registration, and the user's selection must keep meaning the
/// virtual model), and a provider that does not exist becomes one that lists only the virtual models
/// with a keyless `"Virtual model"` auth.
///
/// The api implementations are rebuilt so `pi-virtual` is served by [`unrouted_stream`] and every
/// other api by the provider's own implementation, which is what the original's
/// `isVirtualModel(model) ? unroutedStream(model) : provider.stream(...)` does. Doing it in the api
/// table rather than in a wrapper means a caller that reaches `Provider::stream` — the runtime, the
/// facade, an adapter test — gets the refusal without knowing virtual models exist.
///
/// A keyless auth is a real [`EnvApiKeyAuth`] over no variables: it resolves to nothing, so the
/// provider reports unconfigured rather than fabricating a credential - which is why
/// `ModelRuntime::register_virtual_model` marks a virtual-only provider configured in its snapshot
/// instead of asking auth for it.
#[must_use]
pub fn with_virtual_models(
    provider_id: &str,
    provider: Option<&Provider>,
    virtual_models: &[Model],
) -> Provider {
    let Some(provider) = provider else {
        let auth = ProviderAuth {
            api_key: Some(
                Arc::new(EnvApiKeyAuth::new("Virtual model", Vec::<String>::new()))
                    as Arc<dyn ApiKeyAuth>,
            ),
            oauth: None,
        };
        return Provider::create(CreateProviderOptions {
            id: provider_id.to_owned(),
            name: Some(provider_id.to_owned()),
            models: virtual_models.iter().cloned().map(AnyModel::Chat).collect(),
            auth,
            api: ApiImplementations::Single(Arc::new(unrouted_streams())),
            classifiers: dpi_ai::provider_registry::ClassifierImplementations::empty(),
        })
        .expect("a provider with one api implementation is valid");
    };
    let ids: Vec<&str> = virtual_models
        .iter()
        .map(|model| model.id.as_str())
        .collect();
    let mut models: Vec<AnyModel> = provider
        .all_models()
        .iter()
        .filter(|model| {
            let hidden = model.model_type() == ModelType::Chat
                && !is_any_virtual(model)
                && ids.iter().any(|id| *id == model.id());
            !hidden
        })
        .cloned()
        .collect();
    models.extend(virtual_models.iter().cloned().map(AnyModel::Chat));
    let api = api_with_unrouted_virtual(&provider.api, &models);
    Provider::create(CreateProviderOptions {
        id: provider.id.clone(),
        name: Some(provider.name.clone()),
        models,
        auth: provider.auth.clone(),
        api,
        classifiers: dpi_ai::provider_registry::ClassifierImplementations::empty(),
    })
    .expect("a provider that exists has an api")
}

/// The provider's api implementations with `pi-virtual` routed to [`unrouted_streams`].
///
/// A single implementation is expanded into one entry per api its catalog names. That is not a
/// narrowing: the original's dispatch reaches the base provider only when
/// `base.getModels().some(entry => entry.api === model.api)`, so a model whose api the base catalog
/// does not name is refused there too - by `getApiProvider` answering nothing. A virtual model's api
/// is never inserted from the base, so `pi-virtual` always resolves to the refusal.
fn api_with_unrouted_virtual(
    implementations: &ApiImplementations,
    models: &[AnyModel],
) -> ApiImplementations {
    let unrouted = Arc::new(unrouted_streams());
    let mut by_api = dpi_ai_core::json::OrderedMap::new();
    match implementations {
        ApiImplementations::Single(streams) => {
            for model in models {
                let api = any_model_api(model);
                if api.as_str() == VIRTUAL_MODEL_API || by_api.get(api.as_str()).is_some() {
                    continue;
                }
                by_api.insert(api.as_str(), Arc::clone(streams));
            }
        }
        ApiImplementations::ByApi(declared) => {
            for (api, streams) in declared.iter() {
                by_api.insert(api, Arc::clone(streams));
            }
        }
    }
    by_api.insert(VIRTUAL_MODEL_API, unrouted);
    ApiImplementations::ByApi(by_api)
}

/// The api id a model unions's entry names.
fn any_model_api(model: &AnyModel) -> dpi_ai_core::Api {
    match model {
        AnyModel::Chat(chat) => chat.api.clone(),
        AnyModel::Image(image) => dpi_ai_core::Api::from(image.api.as_str()),
        AnyModel::Classifier(classifier) => dpi_ai_core::Api::from(classifier.api.as_str()),
    }
}

/// `isVirtualModel` for the model union, which is what the catalog filter sees.
#[must_use]
pub fn is_any_virtual(model: &AnyModel) -> bool {
    match model {
        AnyModel::Chat(chat) => is_virtual_model(chat),
        // An image or classifier entry names an image or classifier api, so it can never be the
        // virtual catalog's; the original's `isVirtualModel` reads `api` on the union the same way.
        AnyModel::Image(_) | AnyModel::Classifier(_) => false,
    }
}

/// `filterModels`'s virtual rule: the provider's filter over its physical models, then the virtual
/// ones unfiltered.
///
/// The virtual models are not filtered because their availability is the provider's auth, which the
/// filter is asked about; a filter that dropped a virtual model would make a registered selection
/// disappear for a reason the user cannot see.
#[must_use]
pub fn filter_models(
    models: &[AnyModel],
    credential_filter: Option<&CatalogFilter>,
    virtual_models: &[Model],
) -> Vec<AnyModel> {
    let ids: Vec<&str> = virtual_models
        .iter()
        .map(|model| model.id.as_str())
        .collect();
    let physical: Vec<AnyModel> = models
        .iter()
        .filter(|model| {
            !is_any_virtual(model)
                && !(model.model_type() == ModelType::Chat
                    && ids.iter().any(|id| *id == model.id()))
        })
        .cloned()
        .collect();
    let mut kept = match credential_filter {
        Some(filter) => filter(&physical),
        None => physical,
    };
    kept.extend(models.iter().filter(|model| is_any_virtual(model)).cloned());
    kept
}

/// `filterAllModels`'s virtual rule, when the provider declares one.
///
/// `None` is the original's `filterAllModels && (...)`: a provider without an all-types filter keeps
/// no all-types filter after composition, because the composed one falls back to `filterModels`.
#[must_use]
pub fn filter_all_models(
    models: &[AnyModel],
    credential_filter: Option<&CatalogFilter>,
    virtual_models: &[Model],
) -> Option<Vec<AnyModel>> {
    let filter = credential_filter?;
    let ids: Vec<&str> = virtual_models
        .iter()
        .map(|model| model.id.as_str())
        .collect();
    let physical: Vec<AnyModel> = models
        .iter()
        .filter(|model| {
            !is_any_virtual(model)
                && !(model.model_type() == ModelType::Chat
                    && ids.iter().any(|id| *id == model.id()))
        })
        .cloned()
        .collect();
    let mut kept = filter(&physical);
    kept.extend(models.iter().filter(|model| is_any_virtual(model)).cloned());
    Some(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition() -> VirtualModelDefinition {
        VirtualModelDefinition {
            thinking_levels: Some(vec![ModelThinkingLevel::Low, ModelThinkingLevel::High]),
            context_window: Some(200_000.0),
            max_tokens: Some(8_000.0),
            ..VirtualModelDefinition::new("p", "v", "Virtual")
        }
    }

    #[test]
    fn an_entry_names_the_virtual_api_and_its_own_provider() {
        let model = create_virtual_model(&definition());
        assert_eq!(model.api.as_str(), VIRTUAL_MODEL_API);
        assert_eq!(model.provider.as_str(), "p");
        assert_eq!(model.id, "v");
        assert!(is_virtual_model(&model));
    }

    #[test]
    fn the_level_map_offers_only_the_declared_levels() {
        let model = create_virtual_model(&definition());
        let map = model
            .thinking_level_map
            .expect("a virtual model has a level map");
        assert_eq!(map.low, Some(Some("low".to_owned())));
        assert_eq!(map.high, Some(Some("high".to_owned())));
        assert_eq!(map.off, Some(None), "an undeclared level is hidden");
        assert_eq!(map.medium, Some(None));
        assert!(model.reasoning, "a level other than off means reasoning");
    }

    #[test]
    fn a_definition_without_levels_offers_only_off_and_no_reasoning() {
        let model = create_virtual_model(&VirtualModelDefinition::new("p", "v", "Virtual"));
        let map = model.thinking_level_map.expect("a level map");
        assert_eq!(map.off, Some(Some("off".to_owned())));
        assert_eq!(map.low, Some(None));
        assert!(!model.reasoning);
    }

    #[test]
    fn limits_default_to_unknown_and_input_to_text_and_image() {
        let model = create_virtual_model(&VirtualModelDefinition::new("p", "v", "Virtual"));
        assert_eq!(model.context_window.get(), 0.0);
        assert_eq!(model.max_tokens.get(), 0.0);
        assert_eq!(
            model.input,
            vec![ModelInputModality::Text, ModelInputModality::Image]
        );
    }
}
