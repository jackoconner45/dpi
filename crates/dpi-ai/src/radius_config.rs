// The Radius gateway's model configuration: `providers/radius-config.ts`.
//
// Radius is a gateway that describes its own catalog: the OAuth credential carries a `gatewayConfig`
// with the gateway's base URL and the models it serves, and those entries become `pi-messages` models
// (and `pi-decision` classifiers) for the `radius` provider. The config arrives from a server and from
// `auth.json`, so it is validated before use and an invalid *entry* is dropped rather than failing the
// whole gateway - which is the one behaviour a wrong port gets wrong: `models.filter(isModel)` keeps
// the good entries, it does not require all of them.
//
// Three details are the contract:
//
//   * **`normalizeRadiusGatewayUrl`** adds `https://` to a URL without a scheme (`/^https?:\/\//iu`) and
//     then drops every trailing slash, so a user can paste `radius.pi.dev/` and get a usable base.
//   * **Only the fields the type declares are validated.** An entry missing `reasoning` or `maxTokens`
//     is not a model; an entry with an extra member keeps it, because the config is spread into the
//     built model.
//   * **`loadRadiusGatewayConfig`'s error names the gateway and the status**, with the body trimmed and
//     cut at 512 characters, so a long HTML error page cannot flood a terminal.

use dpi_ai_core::model::ClassifierModelType;
use dpi_ai_core::model::ThinkingLevelMap;
use dpi_ai_core::{
    AnyModel, Api, ClassifierModel, Extra, JsNumber, Model, ModelCost, ModelInputModality,
    ProviderCompat, ProviderId,
};

use crate::auth::OAuthCredential;
use crate::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai_core::json::JsonValue as Value;

/// `DEFAULT_RADIUS_GATEWAY`: the hosted gateway, used when nothing else names one.
pub const DEFAULT_RADIUS_GATEWAY: &str = "https://radius.pi.dev";

/// The longest body fragment an error message carries, before the ellipsis.
const MAX_ERROR_BODY_CHARS: usize = 512;

/// A chat model a gateway config declares.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadiusGatewayModel {
    /// The catalog id.
    pub id: String,
    /// The display name.
    pub name: String,
    /// Whether the model reasons.
    pub reasoning: bool,
    /// Maps dpi thinking levels to gateway values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level_map: Option<ThinkingLevelMap>,
    /// Accepted input modalities.
    pub input: Vec<ModelInputModality>,
    /// Prices.
    pub cost: ModelCost,
    /// The context window in tokens.
    pub context_window: JsNumber,
    /// The output token cap.
    pub max_tokens: JsNumber,
    /// Members this crate does not name, kept because the config is spread into the built model.
    #[serde(flatten)]
    pub extra: Extra,
}

/// A classifier a gateway config declares.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadiusGatewayClassifierModel {
    /// The catalog id.
    pub id: String,
    /// The display name.
    pub name: String,
    /// Accepted input modalities.
    pub input: Vec<ModelInputModality>,
    /// Prices.
    pub cost: ModelCost,
    /// The context window in tokens.
    pub context_window: JsNumber,
    /// Members this crate does not name, kept because the config is spread into the built model.
    #[serde(flatten)]
    pub extra: Extra,
}

/// What a Radius credential carries: the gateway's base URL and its catalogs.
///
/// `classifiers` is omitted rather than written as `null` when the gateway declared none, which is the
/// shape `sanitizeRadiusGatewayConfig` returns.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadiusGatewayConfig {
    /// The gateway's base URL, as the config states it.
    pub base_url: String,
    /// The chat models.
    pub models: Vec<RadiusGatewayModel>,
    /// The classifiers, when the gateway serves any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classifiers: Option<Vec<RadiusGatewayClassifierModel>>,
}

/// `isRadiusGatewayClassifierModel`: the members the type declares, at the trust boundary.
///
/// The config comes from a server and from `auth.json`, so this check cannot be a type: it validates
/// what a `serde` deserialisation would otherwise fail the whole config over.
fn is_radius_gateway_classifier_model(value: &Value) -> bool {
    if value.as_object().is_none() {
        return false;
    }
    value.get("id").and_then(Value::as_str).is_some()
        && value.get("name").and_then(Value::as_str).is_some()
        && value.get("input").and_then(Value::as_array).is_some()
        && value
            .get("cost")
            .is_some_and(|cost| cost.as_object().is_some())
        && value
            .get("contextWindow")
            .and_then(Value::as_number)
            .is_some()
}

/// `isRadiusGatewayModel`: a classifier entry plus `reasoning` and `maxTokens`.
fn is_radius_gateway_model(value: &Value) -> bool {
    if !is_radius_gateway_classifier_model(value) {
        return false;
    }
    value.get("reasoning").and_then(Value::as_bool).is_some()
        && value.get("maxTokens").and_then(Value::as_number).is_some()
}

/// One entry of `models`, deserialised, or `None` for an entry the guard rejected.
fn model_entry(value: &Value) -> Option<RadiusGatewayModel> {
    if !is_radius_gateway_model(value) {
        return None;
    }
    serde_json::from_str(&value.to_json_text()).ok()
}

/// One entry of `classifiers`, deserialised, or `None` for an entry the guard rejected.
fn classifier_entry(value: &Value) -> Option<RadiusGatewayClassifierModel> {
    if !is_radius_gateway_classifier_model(value) {
        return None;
    }
    serde_json::from_str(&value.to_json_text()).ok()
}

/// `sanitizeRadiusGatewayConfig`: the config with invalid entries dropped, or `None` when it is not a
/// config at all.
///
/// `baseUrl` and `models` are required; `classifiers` is kept only when it is an array, and every
/// entry is filtered. Not public in the original either: [`get_radius_credential_config`] and
/// [`load_radius_gateway_config`] are the two callers.
#[must_use]
fn sanitize_radius_gateway_config(value: Option<&Value>) -> Option<RadiusGatewayConfig> {
    let config = value.filter(|value| value.as_object().is_some())?;
    let base_url = config.get("baseUrl").and_then(Value::as_str)?;
    let models = config.get("models").and_then(Value::as_array)?;
    let classifiers = config
        .get("classifiers")
        .and_then(Value::as_array)
        .map(|entries| entries.iter().filter_map(classifier_entry).collect());
    Some(RadiusGatewayConfig {
        base_url: base_url.to_string(),
        models: models.iter().filter_map(model_entry).collect(),
        classifiers,
    })
}

/// `normalizeRadiusGatewayUrl`: `https://` when the caller gave no scheme, then no trailing slashes.
#[must_use]
pub fn normalize_radius_gateway_url(value: &str) -> String {
    let with_scheme = if has_http_scheme(value) {
        value.to_string()
    } else {
        format!("https://{value}")
    };
    with_scheme.trim_end_matches('/').to_string()
}

/// `/^https?:\/\//iu`: case-insensitive, and anchored at the start.
fn has_http_scheme(value: &str) -> bool {
    let lowered = value.to_ascii_lowercase();
    lowered.starts_with("http://") || lowered.starts_with("https://")
}

/// `getRadiusCredentialConfig`: the config an OAuth credential carries, if it carries a valid one.
///
/// The member is `gatewayConfig`, which this crate's [`OAuthCredential`] keeps in its catch-all
/// because only this provider reads it.
#[must_use]
pub fn get_radius_credential_config(
    credential: Option<&OAuthCredential>,
) -> Option<RadiusGatewayConfig> {
    let stored: Option<&Value> =
        credential.and_then(|credential| credential.extra.get("gatewayConfig"));
    sanitize_radius_gateway_config(stored)
}

/// `getRadiusModelsFromConfig`: the config's chat models, as `pi-messages` models for one provider.
#[must_use]
pub fn get_radius_models_from_config(
    provider_id: &str,
    config: &RadiusGatewayConfig,
) -> Vec<Model> {
    config
        .models
        .iter()
        .map(|model| radius_model(provider_id, &config.base_url, model))
        .collect()
}

/// One config entry spread into a `Model`: the entry's own members, then the api, provider and URL.
fn radius_model(provider_id: &str, base_url: &str, model: &RadiusGatewayModel) -> Model {
    Model {
        model_type: None,
        id: model.id.clone(),
        name: model.name.clone(),
        api: Api::from(crate::dpi_messages::API),
        provider: ProviderId::from(provider_id),
        base_url: base_url.to_string(),
        input: model.input.clone(),
        input_limits: None,
        cost: model.cost.clone(),
        headers: None,
        reasoning: model.reasoning,
        thinking_level_map: model.thinking_level_map.clone(),
        prompt_cache: None,
        context_window: model.context_window,
        max_tokens: model.max_tokens,
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        compat: None,
        extra: model.extra.clone(),
    }
}

/// `getRadiusAllModelsFromConfig`: the chat models and the classifiers, chat first.
#[must_use]
pub fn get_radius_all_models_from_config(
    provider_id: &str,
    config: &RadiusGatewayConfig,
) -> Vec<AnyModel> {
    let mut all: Vec<AnyModel> = get_radius_models_from_config(provider_id, config)
        .into_iter()
        .map(AnyModel::Chat)
        .collect();
    for model in config.classifiers.iter().flatten() {
        all.push(AnyModel::Classifier(radius_classifier(
            provider_id,
            &config.base_url,
            model,
        )));
    }
    all
}

/// One classifier entry spread into a `ClassifierModel`.
fn radius_classifier(
    provider_id: &str,
    base_url: &str,
    model: &RadiusGatewayClassifierModel,
) -> ClassifierModel {
    ClassifierModel {
        model_type: ClassifierModelType::Classifier,
        id: model.id.clone(),
        name: model.name.clone(),
        api: dpi_ai_core::ClassifierApi::from("pi-decision"),
        provider: ProviderId::from(provider_id),
        base_url: base_url.to_string(),
        input: model.input.clone(),
        input_limits: None,
        cost: model.cost.clone(),
        headers: None,
        context_window: model.context_window,
        compat: None::<ProviderCompat>,
        extra: model.extra.clone(),
    }
}

/// `getRadiusModels`: the models a credential's config declares, or an empty list without one.
#[must_use]
pub fn get_radius_models(provider_id: &str, credential: Option<&OAuthCredential>) -> Vec<Model> {
    match get_radius_credential_config(credential) {
        Some(config) => get_radius_models_from_config(provider_id, &config),
        None => Vec::new(),
    }
}

/// `truncateHttpBody`: the trimmed body, cut at [`MAX_ERROR_BODY_CHARS`] with an ellipsis.
fn truncate_http_body(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.chars().count() > MAX_ERROR_BODY_CHARS {
        format!(
            "{}…",
            trimmed
                .chars()
                .take(MAX_ERROR_BODY_CHARS)
                .collect::<String>()
        )
    } else {
        trimmed.to_string()
    }
}

/// `loadRadiusGatewayConfig`: `GET <gateway>/v1/config`, validated.
///
/// The original's `fetch` failure propagates as whatever it threw; here it is the transport message.
pub async fn load_radius_gateway_config(
    gateway: &str,
    api_key: Option<&str>,
    http: &dyn HttpClient,
) -> Result<RadiusGatewayConfig, String> {
    let mut headers = dpi_ai_core::json::OrderedMap::new();
    headers.insert("accept", "application/json".to_string());
    if let Some(api_key) = api_key {
        headers.insert("authorization", format!("Bearer {api_key}"));
    }
    let url = format!("{}/v1/config", gateway.trim_end_matches('/'));
    let mut request = HttpRequest::post(url, headers, String::new());
    request.method = "GET".to_string();
    let response = http
        .send(request)
        .await
        .map_err(|error: HttpError| transport_message(&error))?;
    if !(200..300).contains(&response.status) {
        let status = response.status;
        let body = read_body_text(response).await;
        return Err(format!(
            "Could not load Radius config from {gateway}: {status}: {}",
            truncate_http_body(&body)
        ));
    }
    let body = read_body_text(response).await;
    // The original's `await response.json()` throws V8's parse message here. A Rust JSON reader's
    // message is a different string and cannot be made to match, so this reports the crate's standard
    // malformed-body message instead; a body that parses but is not a config is
    // `Invalid Radius config from <gateway>` below, as in the original.
    let value =
        Value::parse(&body).map_err(|_| "Error reading response: malformed JSON.".to_string())?;
    sanitize_radius_gateway_config(Some(&value))
        .ok_or_else(|| format!("Invalid Radius config from {gateway}"))
}

/// The message a transport failure carries, which is `fetch`'s own reason.
fn transport_message(error: &HttpError) -> String {
    match error {
        HttpError::Status { status, .. } => format!("{status}"),
        HttpError::Aborted => "Request aborted".to_string(),
        HttpError::Transport(message) => message.clone(),
    }
}

async fn read_body_text(response: HttpResponse) -> String {
    let mut body: BodyStream = response.body;
    let mut bytes = Vec::new();
    while let Some(chunk) = body.recv().await {
        match chunk {
            Ok(chunk) => bytes.extend_from_slice(&chunk),
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Value {
        Value::parse(
            r#"{"baseUrl":"https://radius.test","models":[
                {"id":"m","name":"M","reasoning":true,"input":["text","image"],
                 "cost":{"input":1,"output":2,"cacheRead":0.5,"cacheWrite":0},
                 "contextWindow":128000,"maxTokens":8192,"extraMember":"kept"},
                {"id":"bad","name":"Bad","input":["text"],
                 "cost":{"input":1,"output":2,"cacheRead":0,"cacheWrite":0},
                 "contextWindow":128000}],
                "classifiers":[{"id":"c","name":"C","input":["text"],
                 "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":8000},
                 {"id":"bad"}]}"#,
        )
        .expect("parses")
    }

    #[test]
    fn an_entry_missing_a_declared_member_is_dropped_and_the_rest_kept() {
        let sanitized = sanitize_radius_gateway_config(Some(&config())).expect("a config");
        assert_eq!(sanitized.models.len(), 1);
        assert_eq!(sanitized.models[0].id, "m");
        assert_eq!(
            sanitized.classifiers.as_ref().map(Vec::len),
            Some(1),
            "the bad classifier is dropped, the good one kept"
        );
    }

    #[test]
    fn a_config_without_base_url_or_models_is_not_a_config() {
        for text in [
            "null",
            "[]",
            r#"{"models":[]}"#,
            r#"{"baseUrl":"https://x"}"#,
            r#"{"baseUrl":"https://x","models":{}}"#,
        ] {
            assert!(
                sanitize_radius_gateway_config(Some(&Value::parse(text).expect("parses")))
                    .is_none(),
                "{text}"
            );
        }
        assert!(sanitize_radius_gateway_config(None).is_none());
    }

    #[test]
    fn a_missing_classifiers_member_stays_absent() {
        let sanitized = sanitize_radius_gateway_config(Some(
            &Value::parse(r#"{"baseUrl":"https://x","models":[]}"#).expect("parses"),
        ))
        .expect("a config");
        assert!(sanitized.classifiers.is_none());
    }

    #[test]
    fn the_url_gets_a_scheme_and_loses_its_trailing_slashes() {
        assert_eq!(
            normalize_radius_gateway_url("radius.pi.dev///"),
            "https://radius.pi.dev"
        );
        assert_eq!(
            normalize_radius_gateway_url("HTTP://radius.pi.dev/"),
            "HTTP://radius.pi.dev"
        );
        assert_eq!(
            normalize_radius_gateway_url("https://radius.pi.dev"),
            "https://radius.pi.dev"
        );
    }

    #[test]
    fn a_config_entry_becomes_a_pi_messages_model_with_the_configs_url() {
        let sanitized = sanitize_radius_gateway_config(Some(&config())).expect("a config");
        let models = get_radius_models_from_config("radius", &sanitized);
        assert_eq!(models.len(), 1);
        let model = &models[0];
        assert_eq!(model.api, Api::from("pi-messages"));
        assert_eq!(model.provider, ProviderId::from("radius"));
        assert_eq!(model.base_url, "https://radius.test");
        assert!(model.reasoning);
        assert_eq!(
            model.extra.get("extraMember").map(|value| value.as_str()),
            Some(Some("kept")),
            "the entry's unknown members survive the spread"
        );
    }

    #[test]
    fn all_models_lists_chat_before_classifiers() {
        let sanitized = sanitize_radius_gateway_config(Some(&config())).expect("a config");
        let all = get_radius_all_models_from_config("radius", &sanitized);
        let kinds: Vec<&str> = all
            .iter()
            .map(|model| match model {
                AnyModel::Chat(_) => "chat",
                AnyModel::Image(_) => "image",
                AnyModel::Classifier(_) => "classifier",
            })
            .collect();
        assert_eq!(kinds, vec!["chat", "classifier"]);
    }

    #[test]
    fn a_credential_without_a_config_yields_no_models() {
        let credential: OAuthCredential = serde_json::from_str(
            r#"{"refresh":"r","access":"a","expires":1,"gatewayConfig":{"baseUrl":"https://x","models":[]}}"#,
        )
        .expect("credential");
        assert!(get_radius_models("radius", Some(&credential)).is_empty());
        assert!(get_radius_credential_config(Some(&credential)).is_some());
    }
}
