// Model descriptors: `BaseModel`, `Model`, `ImageModel`, `ClassifierModel`, and `AnyModel`.
//
// Two structure notes:
//
//   * `Model.compat` is selected from `TApi` in TypeScript, which Rust cannot express as a struct
//     member. It is the superset `ProviderCompat` that `providers/compat-schema.ts` already defines
//     for `models.json` (where every API's compat fields live in one object), so a value valid for
//     one API is valid for the superset and nothing is rejected.
//   * `Model` is `BaseModel` plus its members, written out rather than flattened, because a single
//     flatten level is what keeps unknown members in place: `types.ts` declares `Model extends
//     BaseModel`, and `JSON.stringify` writes one flat object for both.

use serde::{Deserialize, Serialize};

use crate::extra::Extra;
use crate::ids::{Api, ClassifierApi, ImageApi, ProviderId};
use crate::js_number::JsNumber;
use crate::json::{JsonObject, OrderedMap};

/// `ThinkingLevel`: the levels a caller may ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    /// Minimal reasoning.
    Minimal,
    /// Low reasoning.
    Low,
    /// Medium reasoning.
    Medium,
    /// High reasoning.
    High,
    /// Extra-high reasoning, only for selected model families.
    Xhigh,
    /// Maximum reasoning, only for selected model families.
    Max,
}

/// `ModelThinkingLevel`: a model's level, which adds `"off"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelThinkingLevel {
    /// Reasoning off.
    Off,
    /// Minimal reasoning.
    Minimal,
    /// Low reasoning.
    Low,
    /// Medium reasoning.
    Medium,
    /// High reasoning.
    High,
    /// Extra-high reasoning.
    Xhigh,
    /// Maximum reasoning.
    Max,
}

/// `ModelInputModality`: what a model accepts as input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelInputModality {
    /// Text.
    Text,
    /// Images.
    Image,
}

/// `CacheRetention`: how long a prompt cache should live.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheRetention {
    /// Do not cache.
    None,
    /// The provider's short tier.
    Short,
    /// The provider's long tier.
    Long,
}

/// `ThinkingLevelMap`: the provider value sent for each level.
///
/// A missing key uses the provider's default; `null` hides the level. The distinction matters, so
/// each member is an `Option<Option<String>>` written with the same absent/null/value rule as
/// `ClientIdentity.attribution`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingLevelMap {
    /// The `off` level.
    #[serde(
        default,
        with = "crate::identity::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub off: Option<Option<String>>,
    /// The `minimal` level.
    #[serde(
        default,
        with = "crate::identity::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub minimal: Option<Option<String>>,
    /// The `low` level.
    #[serde(
        default,
        with = "crate::identity::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub low: Option<Option<String>>,
    /// The `medium` level.
    #[serde(
        default,
        with = "crate::identity::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub medium: Option<Option<String>>,
    /// The `high` level.
    #[serde(
        default,
        with = "crate::identity::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub high: Option<Option<String>>,
    /// The `xhigh` level.
    #[serde(
        default,
        with = "crate::identity::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub xhigh: Option<Option<String>>,
    /// The `max` level.
    #[serde(
        default,
        with = "crate::identity::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub max: Option<Option<String>>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ModelPromptCache`: best-effort cache lifetime per retention tier, in seconds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPromptCache {
    /// Lifetime of the short tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<JsNumber>,
    /// Lifetime of the long tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long: Option<JsNumber>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// USD prices per million tokens for the four token classes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCostRates {
    /// Input price.
    pub input: JsNumber,
    /// Output price.
    pub output: JsNumber,
    /// Cache-read price.
    pub cache_read: JsNumber,
    /// Cache-write price.
    pub cache_write: JsNumber,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// A request-wide pricing tier.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCostTier {
    /// The tier applies when total request input exceeds this token count.
    pub input_tokens_above: JsNumber,
    /// Input price.
    pub input: JsNumber,
    /// Output price.
    pub output: JsNumber,
    /// Cache-read price.
    pub cache_read: JsNumber,
    /// Cache-write price.
    pub cache_write: JsNumber,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ModelCost`: catalog prices, with optional request-wide tiers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCost {
    /// Input price.
    pub input: JsNumber,
    /// Output price.
    pub output: JsNumber,
    /// Cache-read price.
    pub cache_read: JsNumber,
    /// Cache-write price.
    pub cache_write: JsNumber,
    /// Tiers; the highest matching threshold applies to the whole request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tiers: Option<Vec<ModelCostTier>>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// Cache-safe resize profile applied before a new image enters conversation history.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelImageResizeOptions {
    /// Maximum width in pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<JsNumber>,
    /// Maximum height in pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<JsNumber>,
    /// Maximum base64-encoded payload size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<JsNumber>,
    /// JPEG quality, 1 to 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jpeg_quality: Option<JsNumber>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// Image limits for one request or message.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelImageInputLimits {
    /// The resize profile applied to new images.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resize: Option<ModelImageResizeOptions>,
    /// Maximum images per provider message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_message: Option<JsNumber>,
    /// Maximum images per request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_request: Option<JsNumber>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ModelInputLimits`: provider input limits.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInputLimits {
    /// Maximum serialised request size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_bytes: Option<JsNumber>,
    /// Image limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<ModelImageInputLimits>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `SamplingParams`: arbitrary provider sampling parameters, merged into a request body as-is.
pub type SamplingParams = JsonObject;

/// `ProviderCompat`: every API's compatibility overrides in one object.
///
/// This is `Static<typeof ProviderCompatSchema>` from `providers/compat-schema.ts`, which the
/// original already maintains as the merged superset for `models.json`. It is used for
/// `Model.compat` here because Rust cannot select a compat shape from the `api` string; see the
/// crate docs.
pub type ProviderCompat = JsonObject;

/// `BaseModel`: the members every catalog entry has.
///
/// Kept as its own type for readers coming from `types.ts`, and used by [`AnyModel`]'s shared
/// decoding helpers. Concrete models write these members out rather than nesting this struct, so
/// the wire object stays flat.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaseModel {
    /// The catalog id.
    pub id: String,
    /// The display name.
    pub name: String,
    /// The transport to use.
    pub api: Api,
    /// The provider asked.
    pub provider: ProviderId,
    /// The endpoint.
    pub base_url: String,
    /// Accepted input modalities.
    pub input: Vec<ModelInputModality>,
    /// Provider input limits and cache-safe preprocessing metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limits: Option<ModelInputLimits>,
    /// Prices.
    pub cost: ModelCost,
    /// Extra request headers this model needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<String>>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// A chat model: usable with `stream()` and friends.
///
/// `Default` exists for tests and fixture builders: a caller sets the two or three fields it cares
/// about and takes the rest, which is what the original's `{ ...baseModel, contextWindow }` spread
/// does. It is not a valid model - every identifying field is empty - so a caller that ships one is
/// wrong, and no production path constructs it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    /// Chat is the default model type, so this is present only when a catalog states it.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub model_type: Option<ChatModelType>,
    /// The catalog id.
    pub id: String,
    /// The display name.
    pub name: String,
    /// The transport to use.
    pub api: Api,
    /// The provider asked.
    pub provider: ProviderId,
    /// The endpoint.
    pub base_url: String,
    /// Accepted input modalities.
    pub input: Vec<ModelInputModality>,
    /// Provider input limits and cache-safe preprocessing metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limits: Option<ModelInputLimits>,
    /// Prices.
    pub cost: ModelCost,
    /// Extra request headers this model needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<String>>,
    /// Whether the model reasons.
    pub reasoning: bool,
    /// Maps dpi thinking levels to provider values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level_map: Option<ThinkingLevelMap>,
    /// Prompt cache lifetimes per retention tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache: Option<ModelPromptCache>,
    /// The context window in tokens.
    pub context_window: JsNumber,
    /// The output token cap.
    pub max_tokens: JsNumber,
    /// Default sampling parameters. Per-request keys override these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<SamplingParams>,
    /// Sampling overrides selected by the effective thinking level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params_by_thinking_level: Option<OrderedMap<SamplingParams>>,
    /// Compatibility overrides; auto-detected from `base_url` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<ProviderCompat>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The literal `"chat"` of [`Model::model_type`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatModelType {
    /// `"chat"`.
    #[serde(rename = "chat")]
    Chat,
}

/// An image-generation model: usable with `generateImages()` only.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageModel {
    /// Always `"image"`.
    #[serde(rename = "type")]
    pub model_type: ImageModelType,
    /// The catalog id.
    pub id: String,
    /// The display name.
    pub name: String,
    /// The transport to use.
    pub api: ImageApi,
    /// The provider asked.
    pub provider: ProviderId,
    /// The endpoint.
    pub base_url: String,
    /// Accepted input modalities.
    pub input: Vec<ModelInputModality>,
    /// Provider input limits and cache-safe preprocessing metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limits: Option<ModelInputLimits>,
    /// Prices.
    pub cost: ModelCost,
    /// Extra request headers this model needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<String>>,
    /// Output modalities. Always includes `image`.
    pub output: Vec<ImageModelOutput>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The literal `"image"` of [`ImageModel::model_type`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageModelType {
    /// `"image"`.
    #[serde(rename = "image")]
    Image,
}

/// `ImageModel.output`: `text` means the model can also return text blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageModelOutput {
    /// Text blocks.
    Text,
    /// Image blocks.
    Image,
}

/// A structured classifier model: usable with `classify()` only.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierModel {
    /// Always `"classifier"`.
    #[serde(rename = "type")]
    pub model_type: ClassifierModelType,
    /// The catalog id.
    pub id: String,
    /// The display name.
    pub name: String,
    /// The transport to use.
    pub api: ClassifierApi,
    /// The provider asked.
    pub provider: ProviderId,
    /// The endpoint.
    pub base_url: String,
    /// Accepted input modalities.
    pub input: Vec<ModelInputModality>,
    /// Provider input limits and cache-safe preprocessing metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limits: Option<ModelInputLimits>,
    /// Prices.
    pub cost: ModelCost,
    /// Extra request headers this model needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<String>>,
    /// The context window in tokens.
    pub context_window: JsNumber,
    /// Compatibility overrides; auto-detected when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<ProviderCompat>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The literal `"classifier"` of [`ClassifierModel::model_type`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClassifierModelType {
    /// `"classifier"`.
    #[serde(rename = "classifier")]
    Classifier,
}

/// `ModelType`: what a catalog entry is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelType {
    /// A chat model.
    Chat,
    /// An image-generation model.
    Image,
    /// A classifier model.
    Classifier,
}

/// `AnyModel`: anything a provider can list.
///
/// Dispatch is on `type`; a chat model may omit it, so the chat arm is tried first and the other two
/// arms are only reachable when `type` names them. The two typed arms require their `type` member,
/// and the chat arm accepts a missing one, so the arms are disjoint.
///
/// Not boxed, for the reason given on [`crate::message::Message`]: a catalog entry is deserialised
/// once, read many times, and never swapped between variants.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AnyModel {
    /// A chat model, possibly without a `type` member.
    Chat(Model),
    /// An image-generation model.
    Image(ImageModel),
    /// A classifier model.
    Classifier(ClassifierModel),
}

impl AnyModel {
    /// The model's `type`, defaulting to chat when the catalog omitted it.
    #[must_use]
    pub fn model_type(&self) -> ModelType {
        match self {
            Self::Chat(_) => ModelType::Chat,
            Self::Image(_) => ModelType::Image,
            Self::Classifier(_) => ModelType::Classifier,
        }
    }

    /// The model's id, whatever its type.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Chat(model) => &model.id,
            Self::Image(model) => &model.id,
            Self::Classifier(model) => &model.id,
        }
    }

    /// The provider asked, whatever the model's type.
    ///
    /// This is the identity half of `modelsAreEqual`: two entries are the same model only when the
    /// type, id and provider all agree, which is why the accessors live on the union.
    #[must_use]
    pub fn provider(&self) -> &ProviderId {
        match self {
            Self::Chat(model) => &model.provider,
            Self::Image(model) => &model.provider,
            Self::Classifier(model) => &model.provider,
        }
    }

    /// `{...model, provider}`: the same model under another provider id.
    ///
    /// A provider built by a factory for a configured id (`radiusProvider({ id })`) serves models
    /// whose `provider` field must name that id, not the built-in's. Everything else about the model -
    /// its api, URL, limits and cost - is unchanged, which is what spreading the model keeps.
    #[must_use]
    pub fn rebound(&self, provider_id: &str) -> Self {
        let id = ProviderId::from(provider_id);
        match self {
            Self::Chat(model) => {
                let mut model = model.clone();
                model.provider = id;
                Self::Chat(model)
            }
            Self::Image(model) => {
                let mut model = model.clone();
                model.provider = id;
                Self::Image(model)
            }
            Self::Classifier(model) => {
                let mut model = model.clone();
                model.provider = id;
                Self::Classifier(model)
            }
        }
    }
}

impl From<Model> for AnyModel {
    fn from(value: Model) -> Self {
        Self::Chat(value)
    }
}

impl From<ImageModel> for AnyModel {
    fn from(value: ImageModel) -> Self {
        Self::Image(value)
    }
}

impl From<ClassifierModel> for AnyModel {
    fn from(value: ClassifierModel) -> Self {
        Self::Classifier(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minimal_chat_model_round_trips() {
        let text = r#"{"id":"gpt-x","name":"GPT X","api":"openai-completions","provider":"openai","baseUrl":"https://api.openai.com/v1","input":["text","image"],"cost":{"input":1,"output":2,"cacheRead":0.5,"cacheWrite":0},"reasoning":true,"contextWindow":128000,"maxTokens":4096}"#;
        let model: AnyModel = serde_json::from_str(text).unwrap();
        assert_eq!(model.model_type(), ModelType::Chat);
        assert_eq!(serde_json::to_string(&model).unwrap(), text);
    }

    #[test]
    fn an_omitted_chat_type_is_omitted_again() {
        let text = r#"{"id":"m","name":"M","api":"a","provider":"p","baseUrl":"u","input":[],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"reasoning":false,"contextWindow":1,"maxTokens":1}"#;
        let model: AnyModel = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&model).unwrap(), text);
    }

    #[test]
    fn an_explicit_chat_type_is_kept() {
        let text = r#"{"type":"chat","id":"m","name":"M","api":"a","provider":"p","baseUrl":"u","input":[],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"reasoning":false,"contextWindow":1,"maxTokens":1}"#;
        let model: AnyModel = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&model).unwrap(), text);
    }

    #[test]
    fn image_and_classifier_models_dispatch_on_type() {
        let image = r#"{"type":"image","id":"i","name":"I","api":"openrouter-images","provider":"openrouter","baseUrl":"u","input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"output":["image","text"]}"#;
        let model: AnyModel = serde_json::from_str(image).unwrap();
        assert_eq!(model.model_type(), ModelType::Image);
        assert_eq!(serde_json::to_string(&model).unwrap(), image);

        let classifier = r#"{"type":"classifier","id":"c","name":"C","api":"pi-decision","provider":"dpi","baseUrl":"u","input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":4096}"#;
        let model: AnyModel = serde_json::from_str(classifier).unwrap();
        assert_eq!(model.model_type(), ModelType::Classifier);
        assert_eq!(serde_json::to_string(&model).unwrap(), classifier);
    }

    #[test]
    fn a_thinking_level_map_distinguishes_null_from_absent() {
        let map: ThinkingLevelMap =
            serde_json::from_str(r#"{"off":null,"high":"high","xhigh":"max"}"#).unwrap();
        assert_eq!(map.off, Some(None));
        assert_eq!(map.low, None);
        assert_eq!(
            serde_json::to_string(&map).unwrap(),
            r#"{"off":null,"high":"high","xhigh":"max"}"#
        );
    }

    #[test]
    fn cost_tiers_keep_their_numbers() {
        let text = r#"{"input":3,"output":15,"cacheRead":0.3,"cacheWrite":0,"tiers":[{"inputTokensAbove":200000,"input":6,"output":22.5,"cacheRead":0.6,"cacheWrite":0}]}"#;
        let cost: ModelCost = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&cost).unwrap(), text);
    }

    #[test]
    fn compat_is_the_open_superset() {
        let text = r#"{"id":"m","name":"M","api":"openai-completions","provider":"p","baseUrl":"u","input":[],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"reasoning":false,"contextWindow":1,"maxTokens":1,"compat":{"supportsDeveloperRole":false,"unknownCompat":1e-7}}"#;
        let model: AnyModel = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&model).unwrap(), text);
    }
}
