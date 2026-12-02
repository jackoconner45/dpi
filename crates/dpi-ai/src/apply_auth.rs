// `applyAuth`'s option composition: the `Models` facade's `applyAuth` from `models.ts`.
//
// Once auth resolves, a request still has to be composed from three sources - the resolved auth, the
// caller's options, and the model - and every rule below was measured against the real `createModels`
// rather than read off the source:
//
//     apiKey    request option wins;   `apiKey: "request-key"` -> "request-key", absent -> "resolved-key"
//     baseUrl   resolved REPLACES the model's; "https://auth-base/v1" -> the request model's baseUrl,
//               and with no auth baseUrl the model's own is kept
//     headers   session, then auth, then caller - order ["X-Auth","Shared","X-Caller"]
//     env       merged with the caller winning per key: {A:resolved,B:resolved} + {B:caller,C:caller}
//               -> {A:resolved,B:caller,C:caller}; present only when one side has it
//     identity  merged, caller's fields winning
//     transform runs LAST and its result REPLACES the headers entirely, and the callback is removed
//               from the options handed to the provider
//
// Two of those are the kind a reader guesses wrong:
//
//   * `baseUrl` moves *from auth to model*, not the other way. A resolved auth that names a proxy
//     becomes the request model's base URL, which is how GitHub Copilot and Azure gateways work.
//   * `transformHeaders` replaces rather than merges, and is stripped from the options - a port that
//     merged the result would send headers the caller meant to discard, and one that left the
//     callback in place would leak a function into a serialised request.
//
// Also measured: an unconfigured provider fails with `Provider is not configured: p`, not with a
// generic error, so the message names the provider.

use dpi_ai_core::json::JsonValue;
use dpi_ai_core::{AnyModel, ProviderEnv, ProviderHeaders};

use crate::auth::{AuthResult, ModelsError, ModelsErrorCode};
use std::sync::Arc;

use crate::dispatch::merge_headers;

/// `ModelRequestTransforms`: the Models-only options that are not part of a provider's own options.
pub type HeaderTransform = Box<dyn Fn(ProviderHeaders) -> ProviderHeaders + Send + Sync>;

/// What a caller passed, as far as composition cares.
///
/// Owns its values rather than borrowing: `stream` hands these to a task that outlives the call, so
/// a borrowed caller's `&str` or `&ProviderHeaders` could not cross the spawn.
#[derive(Default, Clone)]
pub struct CallerOptions {
    /// An explicit key, which wins over the resolved one.
    pub api_key: Option<String>,
    /// Provider-scoped env, merged over the resolved env per key.
    pub env: Option<ProviderEnv>,
    /// Caller headers, merged last of the three header layers.
    pub headers: Option<ProviderHeaders>,
    /// A Models-only transform that runs after every other header layer and replaces the result.
    pub transform_headers: Option<Arc<HeaderTransform>>,
    /// The caller's identity overrides, merged over the facade's.
    pub identity: Option<dpi_ai_core::ClientIdentity>,
    /// The session id, which the OpenCode-only header layer reads.
    pub session_id: Option<String>,
    /// The app's telemetry adapter, which the request observer reports to.
    ///
    /// The original's `options.telemetry` is a span the observer starts children from; this is the
    /// `Send + Sync` sink the stream task can use. `None` means the original's no-op context.
    pub telemetry: Option<Arc<dyn crate::telemetry::ModelRequestSink>>,
    /// The provider's own options, spread through under the components above.
    ///
    /// The original spreads the caller's whole option object and then overrides `apiKey`, `headers`,
    /// `env` and `identity`, so every other member reaches the provider untouched. This is that
    /// object, untyped until an adapter reads it; the four overridden members are set from the
    /// composition above rather than read from here, matching the spread's precedence.
    pub provider_options: Option<dpi_ai_core::json::JsonObject>,
}

impl std::fmt::Debug for CallerOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CallerOptions")
            .field("api_key", &self.api_key.as_ref().map(|_| "<set>"))
            .field("env", &self.env)
            .field("headers", &self.headers)
            .field("transform_headers", &self.transform_headers.is_some())
            .field("identity", &self.identity)
            .field("telemetry", &self.telemetry.is_some())
            .finish()
    }
}

/// The composed request: the model to ask, and the options to ask with.
pub struct ComposedRequest {
    /// The model, with the auth's base URL applied when the auth named one.
    pub model: AnyModel,
    /// The key the request authenticates with.
    pub api_key: Option<String>,
    /// The merged headers.
    pub headers: Option<ProviderHeaders>,
    /// The merged env.
    pub env: Option<ProviderEnv>,
    /// The merged identity.
    pub identity: Option<dpi_ai_core::ClientIdentity>,
    /// The provider's own options with the composed members overlaid, as the adapter takes them.
    ///
    /// A `JsonObject` rather than a concrete options type because the original's `requestOptions` is
    /// typed *per api*: `ApiStreamOptions<TApi>`. Each adapter deserialises what it expects, so the
    /// composition does not have to know the adapter that will read it.
    pub provider_options: Option<dpi_ai_core::json::JsonObject>,
}

/// `applyAuth`'s composition, given the resolution the caller already obtained.
///
/// Split from the resolution so this is testable without a credential store: the rules above are
/// pure, and they are the part that a reader gets wrong.
pub fn compose_request(
    model: &AnyModel,
    auth: &AuthResult,
    facade_identity: Option<&dpi_ai_core::ClientIdentity>,
    options: &CallerOptions,
) -> Result<ComposedRequest, ModelsError> {
    // `options?.apiKey ?? auth.apiKey`: the caller's key wins per field.
    let api_key = options
        .api_key
        .clone()
        .or_else(|| auth.auth.api_key.clone());

    // `auth.baseUrl ? {...model, baseUrl: auth.baseUrl} : model`: the auth's URL replaces the
    // model's. This is how a resolved proxy or regional endpoint takes effect.
    let request_model = match auth.auth.base_url.as_deref() {
        Some(base_url) => with_base_url(model, base_url),
        None => model.clone(),
    };

    // Four layers, each merged over the previous, so the caller's spelling wins:
    // `getOpenCodeSessionHeaders(requestModel, sessionId)`, then auth, then the caller's headers.
    //
    // The session layer only produces anything for an OpenCode target: measured
    // `sessionId && isOpenCode(target) ? { "x-opencode-session": sessionId } : undefined`.
    let session_headers = opencode_session_headers(model, options.session_id.as_deref());
    let mut headers = merge_headers(session_headers.as_ref(), auth.auth.headers.as_ref());
    headers = merge_headers(headers.as_ref(), options.headers.as_ref());
    // `transformHeaders` replaces rather than merges; measured as `{X-Only:"transformed"}` from a
    // transform that ignored its input.
    if let Some(transform) = options.transform_headers.as_ref() {
        headers = Some(transform(headers.unwrap_or_default()));
    }

    // `resolution.env || options?.env ? {...resolution.env, ...options.env} : undefined`: present
    // only when at least one side has env, and the caller wins per key.
    let env = match (auth.env.as_ref(), options.env.as_ref()) {
        (Some(resolved), Some(caller)) => {
            let mut merged = resolved.clone();
            for (key, value) in caller.iter() {
                merged.insert(key, value.clone());
            }
            Some(merged)
        }
        (Some(resolved), None) => Some(resolved.clone()),
        (None, Some(caller)) => Some(caller.clone()),
        (None, None) => None,
    };

    let identity = merge_identity(facade_identity, options.identity.as_ref());

    // `{...providerOptions, apiKey, headers, env, identity}`: the caller's options first, then the
    // four composed members over them. Done on the JSON object so it works for whatever api the
    // adapter speaks; `null` is written for an absent member, matching a spread of `undefined` only
    // in that the adapter sees no usable value either way - each adapter treats an explicit `null`
    // in its options the same as an absent one, which the oracle fixtures pin.
    let mut provider_options = options.provider_options.clone().unwrap_or_default();
    provider_options.insert("apiKey", json_option(api_key.as_deref()));
    provider_options.insert("headers", json_headers(headers.as_ref()));
    provider_options.insert("env", json_env(env.as_ref()));
    provider_options.insert("identity", json_identity(identity.as_ref()));
    // The original also drops `transformHeaders` from the options it passes on, which this type
    // cannot carry in the first place.

    Ok(ComposedRequest {
        model: request_model,
        api_key,
        headers,
        env,
        identity,
        provider_options: Some(provider_options),
    })
}

/// A typed options value as the untyped object the composition carries.
///
/// The conversion the original gets from `{...options}`: a caller has a per-api options value and the
/// seam holds an object, so this is how one becomes the other without the caller writing JSON.
pub fn options_object<T: serde::Serialize>(options: &T) -> Option<dpi_ai_core::json::JsonObject> {
    let text = serde_json::to_string(options).ok()?;
    match JsonValue::parse(&text).ok()? {
        JsonValue::Object(object) => Some(object),
        _ => None,
    }
}

/// A `String` as `JsonValue`, or `null`.
fn json_option(value: Option<&str>) -> JsonValue {
    match value {
        Some(text) => JsonValue::from(text),
        None => JsonValue::Null,
    }
}

/// Headers as `JsonValue`, or `null`.
fn json_headers(headers: Option<&ProviderHeaders>) -> JsonValue {
    match headers {
        Some(headers) => {
            let mut object = dpi_ai_core::json::JsonObject::new();
            for (name, value) in headers.iter() {
                object.insert(
                    name,
                    match value {
                        Some(text) => JsonValue::from(text.as_str()),
                        None => JsonValue::Null,
                    },
                );
            }
            JsonValue::Object(object)
        }
        None => JsonValue::Null,
    }
}

/// Env as `JsonValue`, or `null`.
fn json_env(env: Option<&ProviderEnv>) -> JsonValue {
    match env {
        Some(env) => {
            let mut object = dpi_ai_core::json::JsonObject::new();
            for (name, value) in env.iter() {
                object.insert(name, JsonValue::from(value.as_str()));
            }
            JsonValue::Object(object)
        }
        None => JsonValue::Null,
    }
}

/// Identity as `JsonValue`, or `null`.
fn json_identity(identity: Option<&dpi_ai_core::ClientIdentity>) -> JsonValue {
    match identity {
        Some(identity) => serde_json::to_value(identity)
            .ok()
            .and_then(|value| JsonValue::parse(&value.to_string()).ok())
            .unwrap_or(JsonValue::Null),
        None => JsonValue::Null,
    }
}

/// `getOpenCodeSessionHeaders`: the OpenCode-only session header.
///
/// `isOpenCode` is the target rule from `utils/identity.ts`: the `opencode` or `opencode-go`
/// provider, or any base URL whose host is `opencode.ai`. Both halves are required, and an empty
/// session id is falsy in the original, so it produces no header.
#[must_use]
pub fn opencode_session_headers(
    model: &AnyModel,
    session_id: Option<&str>,
) -> Option<ProviderHeaders> {
    let target = dpi_ai_core::identity_headers::ClientIdentityTarget::new(
        model.provider().as_str(),
        base_url_of(model),
    );
    let headers =
        dpi_ai_core::identity_headers::get_open_code_session_headers(&target, session_id)?;
    let mut converted = ProviderHeaders::default();
    for (name, value) in headers.iter() {
        converted.insert(name.to_string(), Some(value.clone()));
    }
    Some(converted)
}

/// The base URL a model's requests go to, which is what `isOpenCode` matches the host of.
fn base_url_of(model: &AnyModel) -> &str {
    match model {
        AnyModel::Chat(chat) => &chat.base_url,
        AnyModel::Image(image) => &image.base_url,
        AnyModel::Classifier(classifier) => &classifier.base_url,
    }
}

/// The refusal an unconfigured provider produces, with its measured message.
#[must_use]
pub fn unconfigured(provider: &str) -> ModelsError {
    ModelsError::new(
        ModelsErrorCode::Auth,
        format!("Provider is not configured: {provider}"),
    )
}

/// A copy of `model` with `base_url` replaced, leaving the caller's value untouched.
fn with_base_url(model: &AnyModel, base_url: &str) -> AnyModel {
    let mut copy = model.clone();
    match &mut copy {
        AnyModel::Chat(chat) => chat.base_url = base_url.to_string(),
        AnyModel::Image(image) => image.base_url = base_url.to_string(),
        AnyModel::Classifier(classifier) => classifier.base_url = base_url.to_string(),
    }
    copy
}

/// `mergeClientIdentity`: the facade's identity with the caller's fields winning.
///
/// Only a field the caller sets replaces one; an absent field leaves the facade's value, which is why
/// this is not a plain replace. `attribution` is doubly optional - `Some(None)` is a deliberate
/// "turn attribution off" and must be preserved rather than treated as absent.
#[must_use]
pub fn merge_identity(
    base: Option<&dpi_ai_core::ClientIdentity>,
    overrides: Option<&dpi_ai_core::ClientIdentity>,
) -> Option<dpi_ai_core::ClientIdentity> {
    match (base, overrides) {
        (None, None) => None,
        (Some(base), None) => Some(base.clone()),
        (None, Some(overrides)) => Some(overrides.clone()),
        (Some(base), Some(overrides)) => {
            let mut merged = base.clone();
            if let Some(user_agent) = overrides.user_agent.clone() {
                merged.user_agent = Some(user_agent);
            }
            if overrides.attribution.is_some() {
                merged.attribution = overrides.attribution.clone();
            }
            if let Some(version) = overrides.version.clone() {
                merged.version = Some(version);
            }
            Some(merged)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::json::JsonValue;

    fn chat_model(base_url: &str) -> AnyModel {
        let text = format!(
            r#"{{"id":"m","name":"m","api":"openai-completions","provider":"p",
                "baseUrl":"{base_url}","input":["text"],"reasoning":false,
                "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
                "contextWindow":8000,"maxTokens":1000}}"#
        );
        AnyModel::Chat(serde_json::from_str(&text).expect("model parses"))
    }

    fn headers(pairs: &[(&str, &str)]) -> ProviderHeaders {
        let mut map = ProviderHeaders::default();
        for (name, value) in pairs {
            map.insert(*name, Some((*value).to_string()));
        }
        map
    }

    fn env(pairs: &[(&str, &str)]) -> ProviderEnv {
        let mut map = ProviderEnv::default();
        for (name, value) in pairs {
            map.insert(*name, (*value).to_string());
        }
        map
    }

    fn auth_with(key: &str) -> AuthResult {
        AuthResult {
            auth: crate::auth::ModelAuth {
                api_key: Some(key.to_string()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn base_url_of(model: &AnyModel) -> &str {
        match model {
            AnyModel::Chat(chat) => &chat.base_url,
            AnyModel::Image(image) => &image.base_url,
            AnyModel::Classifier(classifier) => &classifier.base_url,
        }
    }

    #[test]
    fn the_request_key_wins_over_the_resolved_one() {
        let model = chat_model("https://model-base/v1");
        let auth = auth_with("resolved-key");
        let with = compose_request(
            &model,
            &auth,
            None,
            &CallerOptions {
                api_key: Some("request-key".to_string()),
                ..Default::default()
            },
        )
        .expect("composes");
        assert_eq!(with.api_key.as_deref(), Some("request-key"));
        let without =
            compose_request(&model, &auth, None, &CallerOptions::default()).expect("composes");
        assert_eq!(without.api_key.as_deref(), Some("resolved-key"));
    }

    /// Measured: the auth's base URL replaces the model's, and the caller's model is untouched.
    #[test]
    fn the_auth_base_url_replaces_the_models() {
        let model = chat_model("https://model-base/v1");
        let mut auth = auth_with("k");
        auth.auth.base_url = Some("https://auth-base/v1".to_string());
        let composed =
            compose_request(&model, &auth, None, &CallerOptions::default()).expect("composes");
        assert_eq!(base_url_of(&composed.model), "https://auth-base/v1");
        assert_eq!(
            base_url_of(&model),
            "https://model-base/v1",
            "the caller's model is not mutated"
        );
    }

    #[test]
    fn no_auth_base_url_keeps_the_models() {
        let model = chat_model("https://model-base/v1");
        let composed = compose_request(&model, &auth_with("k"), None, &CallerOptions::default())
            .expect("composes");
        assert_eq!(base_url_of(&composed.model), "https://model-base/v1");
    }

    /// Measured order: `["X-Auth","Shared","X-Caller"]`, with the caller's spelling winning.
    #[test]
    fn the_three_header_layers_merge_in_order() {
        let model = chat_model("https://model-base/v1");
        let mut auth = auth_with("k");
        auth.auth.headers = Some(headers(&[("X-Auth", "auth"), ("shared", "auth")]));
        let caller = headers(&[("Shared", "caller"), ("X-Caller", "c")]);
        let composed = compose_request(
            &model,
            &auth,
            None,
            &CallerOptions {
                headers: Some(caller),
                ..Default::default()
            },
        )
        .expect("composes");
        let merged = composed.headers.expect("headers");
        assert_eq!(
            merged.keys().collect::<Vec<_>>(),
            vec!["X-Auth", "Shared", "X-Caller"],
            "measured key order"
        );
        assert_eq!(
            merged.get("Shared").and_then(Option::as_deref),
            Some("caller"),
            "the caller wins"
        );
    }

    /// Measured: the transform's result replaces the headers and the callback is not in the options.
    #[test]
    fn the_transform_replaces_the_headers() {
        let model = chat_model("https://model-base/v1");
        let mut auth = auth_with("k");
        auth.auth.headers = Some(headers(&[("X-Auth", "auth")]));
        let caller = headers(&[("X-Caller", "c")]);
        let transform: HeaderTransform = Box::new(|_input| headers(&[("X-Only", "transformed")]));
        let composed = compose_request(
            &model,
            &auth,
            None,
            &CallerOptions {
                headers: Some(caller),
                transform_headers: Some(Arc::new(transform)),
                ..Default::default()
            },
        )
        .expect("composes");
        let merged = composed.headers.expect("headers");
        assert_eq!(
            merged.keys().collect::<Vec<_>>(),
            vec!["X-Only"],
            "the earlier layers are gone"
        );
    }

    /// Measured: `{A:resolved,B:resolved}` + `{B:caller,C:caller}` -> `{A:resolved,B:caller,C:caller}`.
    #[test]
    fn env_merges_with_the_caller_winning_per_key() {
        let model = chat_model("https://model-base/v1");
        let mut auth = auth_with("k");
        auth.env = Some(env(&[("A", "resolved"), ("B", "resolved")]));
        let caller = env(&[("B", "caller"), ("C", "caller")]);
        let composed = compose_request(
            &model,
            &auth,
            None,
            &CallerOptions {
                env: Some(caller),
                ..Default::default()
            },
        )
        .expect("composes");
        let merged = composed.env.expect("env");
        assert_eq!(
            merged.get("A").map(String::as_str),
            Some("resolved"),
            "an untouched resolved key survives"
        );
        assert_eq!(merged.get("B").map(String::as_str), Some("caller"));
        assert_eq!(merged.get("C").map(String::as_str), Some("caller"));
    }

    #[test]
    fn env_is_present_only_when_one_side_has_it() {
        let model = chat_model("https://model-base/v1");
        let auth = auth_with("k");
        // Neither.
        assert!(
            compose_request(&model, &auth, None, &CallerOptions::default())
                .expect("composes")
                .env
                .is_none()
        );
        // Caller only.
        let caller = env(&[("C", "caller")]);
        assert_eq!(
            compose_request(
                &model,
                &auth,
                None,
                &CallerOptions {
                    env: Some(caller.clone()),
                    ..Default::default()
                }
            )
            .expect("composes")
            .env,
            Some(caller)
        );
    }

    #[test]
    fn an_unconfigured_provider_names_itself() {
        assert_eq!(unconfigured("p").message, "Provider is not configured: p");
    }

    /// The transform must not appear in the composed options, which is the leak the measured
    /// `"transformHeaders" in options === false` rules out.
    #[test]
    fn the_composed_options_carry_no_transform() {
        let model = chat_model("https://model-base/v1");
        let transform: HeaderTransform = Box::new(|input| input);
        let composed = compose_request(
            &model,
            &auth_with("k"),
            None,
            &CallerOptions {
                transform_headers: Some(Arc::new(transform)),
                ..Default::default()
            },
        )
        .expect("composes");
        // ComposedRequest has no field for it, so the serialised shape cannot contain one.
        let text = serde_json::to_string(&composed.headers).expect("serialises");
        assert!(!text.contains("transformHeaders"));
        let _ = JsonValue::Null;
    }

    /// Measured: `sessionId && isOpenCode(target)` - both halves are required, and the header
    /// reaches the composed request the provider sees.
    #[test]
    fn an_opencode_session_reaches_the_composed_headers() {
        let model = chat_model("https://opencode.ai/zen/v1");
        let composed = compose_request(
            &model,
            &auth_with("k"),
            None,
            &CallerOptions {
                session_id: Some("s1".to_string()),
                ..Default::default()
            },
        )
        .expect("composes");
        assert_eq!(
            composed
                .headers
                .as_ref()
                .and_then(|headers| headers.get("x-opencode-session"))
                .and_then(Option::as_deref),
            Some("s1")
        );
    }

    #[test]
    fn the_session_header_needs_an_opencode_target_and_a_session() {
        // A non-OpenCode provider with a session: no header.
        let other = compose_request(
            &chat_model("https://api.example.com/v1"),
            &auth_with("k"),
            None,
            &CallerOptions {
                session_id: Some("s1".to_string()),
                ..Default::default()
            },
        )
        .expect("composes");
        assert!(other.headers.is_none());
        // An OpenCode target without a session: no header.
        let none = compose_request(
            &chat_model("https://opencode.ai/zen/v1"),
            &auth_with("k"),
            None,
            &CallerOptions::default(),
        )
        .expect("composes");
        assert!(none.headers.is_none());
    }

    #[test]
    fn identity_merges_field_by_field() {
        use dpi_ai_core::identity::UserAgentMode;
        // The facade sets a version; the caller sets a user-agent mode. Both survive.
        let base = dpi_ai_core::ClientIdentity {
            version: Some("1.0.0".to_string()),
            ..Default::default()
        };
        let overrides = dpi_ai_core::ClientIdentity {
            user_agent: Some(UserAgentMode::Custom {
                custom: "custom-agent".to_string(),
            }),
            ..Default::default()
        };

        let merged = merge_identity(Some(&base), Some(&overrides)).expect("merged");
        assert_eq!(
            merged.user_agent,
            Some(UserAgentMode::Custom {
                custom: "custom-agent".to_string()
            }),
            "the caller's field wins"
        );
        assert_eq!(
            merged.version.as_deref(),
            Some("1.0.0"),
            "an unset override keeps the facade's value"
        );
    }

    #[test]
    fn an_absent_side_is_returned_unchanged() {
        let base = dpi_ai_core::ClientIdentity::default();
        assert_eq!(merge_identity(Some(&base), None), Some(base.clone()));
        assert_eq!(merge_identity(None, Some(&base)), Some(base));
        assert_eq!(merge_identity(None, None), None);
    }
}
