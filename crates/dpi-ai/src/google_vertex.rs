// The Vertex adapter: Google Cloud's Vertex AI.
//
// `api/google-vertex.ts` is the Gemini adapter with a different endpoint and a different credential
// story. Everything from `contents` to the event sequence is [`crate::google_shared`]; this module owns
// the URL, the auth branch and the two `*ToVertex` converter differences (which live in the shared
// layer behind [`Wire::Vertex`]).
//
// ## The two credential branches
//
// An API key sends `x-goog-api-key` to `https://aiplatform.googleapis.com`. Without one the adapter
// resolves a project and a location - from the options, then from `GOOGLE_CLOUD_PROJECT`/
// `GCLOUD_PROJECT` and `GOOGLE_CLOUD_LOCATION` - and each missing piece is its own message. A key that
// is empty, whitespace, the `gcp-vertex-credentials` marker, or a `<placeholder>` is *not* a key and
// falls through to that branch.
//
// ## Why ADC is not implemented
//
// The ADC branch hands the project and location to `google-auth-library`, which locates credentials
// (a key file, `gcloud`'s own file, or the metadata server) and exchanges them for a bearer token. That
// library's search and signing have no Rust equivalent here, and its `fetch` cannot be intercepted, so
// the exchange cannot be recorded. The port therefore reproduces the observable outcome of a host with
// no usable credentials - `Could not load the default credentials...` - and reports it as the
// documented gap: a deployment that relies on ADC will not authenticate through this adapter. A
// deployment that passes an API key is unaffected, and that is the branch both oracles pin.
//
// ## The endpoint
//
// ```text
// POST <base or https://aiplatform.googleapis.com>/[v1/]publishers/google/models/<id>:streamGenerateContent?alt=sse
// ```
//
// The base URL is the model's, unless it is empty or still carries the catalog's `{location}` template,
// in which case the SDK's own host is used. `v1` is dropped only when the model's base URL already has a
// version-shaped path segment (`v1`, `v2`, `v1beta1`), because the SDK would otherwise append a second
// one.

use std::sync::Arc;

use dpi_ai_core::json::JsonValue;
use dpi_ai_core::model::Model;
use dpi_ai_core::provider_options::{GoogleThinking, GoogleToolChoice};
use dpi_ai_core::stream::{AssistantMessageEventStream, ErrorReason, StreamTiming};
use dpi_ai_core::{
    AssistantMessageEvent, Context, Extra, GoogleVertexOptions, JsNumber, RequestHooks, Runtime,
    StopReason,
};

use crate::clock::Clock;
use crate::google_shared::{
    self, GoogleStreamState, RequestParts, Wire, get_google_budget, resolve_google_thinking_level,
    uses_google_thinking_level,
};
use crate::headers::Headers;
use crate::http::HttpClient;
use crate::identity::{get_identity_headers, target_of};
use crate::models::{as_model_thinking_level, build_base_options, clamp_thinking_level};

/// The wire name of this API, as `Model.api` carries it.
pub const API: &str = "google-vertex";

/// The prefix a blocked-prompt message carries.
pub const PROVIDER_NAME: &str = "Google Vertex";

/// `API_VERSION`: the version the adapter appends unless the base URL already names one.
const API_VERSION: &str = "v1";

/// The SDK's Vertex endpoint, used when the model names no usable base URL.
const DEFAULT_BASE_URL: &str = "https://aiplatform.googleapis.com";

/// `GCP_VERTEX_CREDENTIALS_MARKER`: the agent's marker for "use Vertex's own credentials".
const CREDENTIALS_MARKER: &str = "gcp-vertex-credentials";

/// `LIBRARY_LABEL`: the SDK name and version, fixed by the pinned dependency.
const LIBRARY_LABEL: &str = "google-genai-sdk/3.6.1";
/// `LANGUAGE_LABEL_PREFIX`: the SDK's own label for the runtime.
const LANGUAGE_LABEL_PREFIX: &str = "gl-node/";

/// The message `google-auth-library` produces when no credential source is usable.
///
/// Reproduced verbatim because it is what a caller reads; see the module comment for why the exchange
/// itself is not performed.
const ADC_UNAVAILABLE: &str = "Could not load the default credentials. Browse to https://cloud.google.com/docs/authentication/getting-started for more information.";

/// Everything one request needs besides the model, the context and the options.
#[derive(Clone)]
pub struct GoogleVertexRequest {
    /// The client to send through.
    pub http: Arc<dyn HttpClient>,
    /// The clock for the message timestamp and the derived tool-call ids.
    pub clock: Clock,
    /// The caller's hooks.
    pub hooks: RequestHooks,
    /// The runtime description for a detailed `User-Agent` and the SDK's language label.
    pub runtime: Option<Runtime>,
}

impl std::fmt::Debug for GoogleVertexRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GoogleVertexRequest")
            .field("clock", &self.clock)
            .field("hooks", &self.hooks)
            .field("runtime", &self.runtime)
            .finish()
    }
}

/// `stream`: one request, and the event stream its response produces.
pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<&GoogleVertexOptions>,
    request: &GoogleVertexRequest,
) -> AssistantMessageEventStream {
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
    let producer = sender.clone();
    let task_model = model.clone();
    let task_context = context.clone();
    let task_options = options.cloned();
    let task_request = request.clone();
    let body = async move {
        let mut state = GoogleStreamState::new(
            &task_model,
            task_request.clock.now(),
            task_request.clock.clone(),
            API,
            PROVIDER_NAME,
        );
        let built = build_request(
            &task_model,
            &task_context,
            task_options.as_ref(),
            task_request.clock.clone(),
            task_request.runtime.as_ref(),
        );
        let outcome = match built {
            Ok(http_request) => {
                google_shared::execute(
                    task_request.http.as_ref(),
                    &task_request.hooks,
                    http_request,
                    &mut state,
                    &producer,
                )
                .await
            }
            Err(message) => Err(google_shared::StreamFailure::Message(message)),
        };
        if let Err(failure) = outcome {
            let aborted = task_request
                .hooks
                .cancel
                .as_ref()
                .is_some_and(dpi_ai_core::CancelToken::is_cancelled);
            state.output.stop_reason = if aborted {
                StopReason::Aborted
            } else {
                StopReason::Error
            };
            state.output.error_message = Some(failure.message());
            producer.push(AssistantMessageEvent::Error {
                reason: if aborted {
                    ErrorReason::Aborted
                } else {
                    ErrorReason::Error
                },
                error: state.output,
                extra: Extra::new(),
            });
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(body);
        }
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime builds")
            .block_on(body),
    }
    stream
}

/// `streamSimple`: the neutral options mapped onto the Vertex thinking config.
///
/// Identical to the Gemini adapter's mapping; the two differ only in the endpoint and the credentials.
pub fn simple_options(
    model: &Model,
    options: &dpi_ai_core::SimpleStreamOptions,
    estimated_input_tokens: f64,
) -> Result<GoogleVertexOptions, String> {
    // `buildBaseOptions(model, context, options, undefined)`: with no explicit key the neutral
    // options' own `apiKey` is what the original falls back to, so it is passed as the key.
    let base = build_base_options(
        model,
        estimated_input_tokens,
        Some(options),
        options.api_key.clone(),
    );
    let tool_choice = options.tool_choice.map(|choice| match choice {
        dpi_ai_core::ToolChoice::Auto => GoogleToolChoice::Auto,
        dpi_ai_core::ToolChoice::None => GoogleToolChoice::None,
    });
    let disabled = Some(GoogleThinking {
        enabled: false,
        budget_tokens: None,
        level: None,
        extra: Extra::new(),
    });
    let base_options = |thinking: Option<GoogleThinking>| GoogleVertexOptions {
        api_key: base.api_key.clone(),
        env: base.env.clone(),
        headers: base.headers.clone(),
        identity: base.identity.clone(),
        timeout_ms: base.timeout_ms,
        max_retries: base.max_retries,
        max_retry_delay_ms: base.max_retry_delay_ms,
        temperature: base.temperature,
        sampling_params: base.sampling_params.clone(),
        max_tokens: base.max_tokens,
        transport: base.transport,
        cache_retention: base.cache_retention,
        session_id: base.session_id.clone(),
        disable_continuation: base.disable_continuation,
        websocket_connect_timeout_ms: base.websocket_connect_timeout_ms,
        metadata: base.metadata.clone(),
        tool_choice,
        thinking,
        project: None,
        location: None,
        extra: Extra::new(),
    };
    let Some(reasoning) = options.reasoning else {
        return Ok(base_options(disabled));
    };
    let clamped = clamp_thinking_level(model, as_model_thinking_level(reasoning));
    if clamped == dpi_ai_core::ModelThinkingLevel::Off {
        return Ok(base_options(disabled));
    }
    let resolved = resolve_google_thinking_level(model, clamped)?;
    if uses_google_thinking_level(model) {
        return Ok(base_options(Some(GoogleThinking {
            enabled: true,
            budget_tokens: None,
            level: Some(resolved.name()),
            extra: Extra::new(),
        })));
    }
    Ok(base_options(Some(GoogleThinking {
        enabled: true,
        budget_tokens: Some(JsNumber::new(get_google_budget(
            model,
            resolved,
            options.thinking_budgets.as_ref(),
        ))),
        level: None,
        extra: Extra::new(),
    })))
}

/// The request the adapter builds, before it is sent.
pub fn build_request(
    model: &Model,
    context: &Context,
    options: Option<&GoogleVertexOptions>,
    clock: Clock,
    runtime: Option<&Runtime>,
) -> Result<crate::http::HttpRequest, String> {
    let api_key = resolve_api_key(options);
    let Some(api_key) = api_key else {
        // Credential resolution happens before the request exists, so a missing project or location
        // fails the turn without sending: that is the order the original runs in.
        resolve_project(options)?;
        resolve_location(options)?;
        return Err(ADC_UNAVAILABLE.to_string());
    };
    if model.id.contains("..") || model.id.contains('?') || model.id.contains('&') {
        return Err("invalid model parameter".to_string());
    }

    let parts = RequestParts {
        temperature: options.and_then(|options| options.temperature),
        max_tokens: options.and_then(|options| options.max_tokens),
        tool_choice: options
            .and_then(|options| options.tool_choice)
            .map(tool_choice_name),
        thinking: options.and_then(|options| options.thinking.as_ref()),
    };
    let body = google_shared::build_body(model, context, &parts, Wire::Vertex, clock)?;

    let mut request = crate::http::HttpRequest::post(
        stream_url(model),
        build_headers(model, options, runtime, &api_key),
        JsonValue::Object(body).to_json_text(),
    );
    request.cancel = None;
    request.timeout = options
        .and_then(|options| options.timeout_ms)
        .map(|milliseconds| std::time::Duration::from_secs_f64(milliseconds.get() / 1000.0));
    Ok(request)
}

/// `resolveApiKey`: an unusable key is no key.
///
/// An empty or whitespace value, the agent's own marker, and a `<placeholder>` all fall through to the
/// credential branch, which is what makes a not-yet-filled catalog entry fail with the project message
/// rather than sending a bogus key.
fn resolve_api_key(options: Option<&GoogleVertexOptions>) -> Option<String> {
    let key = options
        .and_then(|options| options.api_key.as_deref())
        .map(str::trim)?;
    if key.is_empty() || key == CREDENTIALS_MARKER || is_placeholder(key) {
        return None;
    }
    Some(key.to_string())
}

/// `isPlaceholderApiKey`: `<...>`.
fn is_placeholder(key: &str) -> bool {
    key.len() >= 2
        && key.starts_with('<')
        && key.ends_with('>')
        && !key[1..key.len() - 1].contains('>')
}

/// `resolveProject`: the option, then `GOOGLE_CLOUD_PROJECT`, then `GCLOUD_PROJECT`.
fn resolve_project(options: Option<&GoogleVertexOptions>) -> Result<String, String> {
    let env = options.and_then(|options| options.env.as_ref());
    options
        .and_then(|options| options.project.clone())
        .filter(|project| !project.is_empty())
        .or_else(|| crate::dpi_messages::provider_env_value("GOOGLE_CLOUD_PROJECT", env))
        .or_else(|| crate::dpi_messages::provider_env_value("GCLOUD_PROJECT", env))
        .ok_or_else(|| {
            "Vertex AI requires a project ID. Set GOOGLE_CLOUD_PROJECT/GCLOUD_PROJECT or pass project in options."
                .to_string()
        })
}

/// `resolveLocation`: the option, then `GOOGLE_CLOUD_LOCATION`.
fn resolve_location(options: Option<&GoogleVertexOptions>) -> Result<String, String> {
    let env = options.and_then(|options| options.env.as_ref());
    options
        .and_then(|options| options.location.clone())
        .filter(|location| !location.is_empty())
        .or_else(|| crate::dpi_messages::provider_env_value("GOOGLE_CLOUD_LOCATION", env))
        .ok_or_else(|| {
            "Vertex AI requires a location. Set GOOGLE_CLOUD_LOCATION or pass location in options."
                .to_string()
        })
}

/// `toolChoice` as the string the shared layer maps.
fn tool_choice_name(choice: GoogleToolChoice) -> &'static str {
    match choice {
        GoogleToolChoice::Auto => "auto",
        GoogleToolChoice::None => "none",
        GoogleToolChoice::Any => "any",
    }
}

/// `<base>/[version/]publishers/google/models/<id>:streamGenerateContent?alt=sse`.
#[must_use]
pub fn stream_url(model: &Model) -> String {
    let base = resolve_base_url(&model.base_url);
    let path = model_path(&model.id);
    let joined = if !base_url_has_version(&base) {
        format!("{base}/{API_VERSION}/{path}")
    } else {
        format!("{base}/{path}")
    };
    format!("{joined}:streamGenerateContent?alt=sse")
}

/// `resolveCustomBaseUrl`: a template or an empty value means the SDK's own host.
fn resolve_base_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.contains("{location}") {
        return DEFAULT_BASE_URL.to_string();
    }
    trimmed.to_string()
}

/// `baseUrlIncludesApiVersion`: whether any path segment is `v<n>` or `v<n>beta<n>`.
///
/// A version segment anywhere in the path suppresses the adapter's own `v1`, because the SDK joins
/// `<base>/<version>/<path>` and a second version would change the resource path.
fn base_url_has_version(base_url: &str) -> bool {
    base_url
        .split("://")
        .nth(1)
        .unwrap_or(base_url)
        .split('/')
        .any(is_version_segment)
}

/// `/^v\d+(?:beta\d*)?$/`.
fn is_version_segment(segment: &str) -> bool {
    let Some(rest) = segment.strip_prefix('v') else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let rest = &rest[digits..];
    rest.is_empty()
        || rest
            .strip_prefix("beta")
            .is_some_and(|tail| tail.bytes().all(|byte| byte.is_ascii_digit()))
}

/// `tModel` for Vertex: a bare id becomes `publishers/google/models/<id>`.
fn model_path(id: &str) -> String {
    if id.starts_with("publishers/") || id.starts_with("projects/") || id.starts_with("models/") {
        return id.to_string();
    }
    match id.split_once('/') {
        Some((publisher, model)) => format!("publishers/{publisher}/models/{model}"),
        None => format!("publishers/google/models/{id}"),
    }
}

/// The header record the SDK sends.
fn build_headers(
    model: &Model,
    options: Option<&GoogleVertexOptions>,
    runtime: Option<&Runtime>,
    api_key: &str,
) -> dpi_ai_core::json::OrderedMap<String> {
    let mut headers = Headers::new();
    for (name, value) in get_identity_headers(
        &target_of(model.provider.as_str(), &model.base_url),
        options.and_then(|options| options.identity.as_ref()),
        runtime,
    )
    .iter()
    {
        headers.set(name, value);
    }
    for source in [
        model.headers.as_ref().map(|record| {
            let mut map = dpi_ai_core::json::OrderedMap::new();
            for (name, value) in record.iter() {
                map.insert(name.to_string(), Some(value.to_string()));
            }
            map
        }),
        options.and_then(|options| options.headers.clone()),
    ]
    .into_iter()
    .flatten()
    {
        for (name, value) in source.iter() {
            match value {
                Some(value) => headers.set(name, value),
                None => headers.delete(name),
            }
        }
    }
    headers.set("content-type", "application/json");
    headers.set("x-goog-api-client", &client_label(runtime));
    headers.set("x-goog-api-key", api_key);
    headers.to_record()
}

/// `LIBRARY_LABEL` plus the runtime's language label, as `getDefaultHeaders` builds it.
fn client_label(runtime: Option<&Runtime>) -> String {
    match runtime.and_then(|runtime| runtime.runtime.as_ref()) {
        Some((_, version)) => format!("{LIBRARY_LABEL} {LANGUAGE_LABEL_PREFIX}{version}"),
        None => LIBRARY_LABEL.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str, base_url: &str) -> Model {
        serde_json::from_str(&format!(
            r#"{{"id":"{id}","name":"G","api":"google-vertex","provider":"google-vertex",
                "baseUrl":"{base_url}","input":["text","image"],
                "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
                "reasoning":true,"contextWindow":1000,"maxTokens":100}}"#
        ))
        .expect("model")
    }

    fn url(id: &str, base: &str) -> String {
        stream_url(&model(id, base))
    }

    #[test]
    fn the_location_template_falls_back_to_the_sdk_host() {
        assert_eq!(
            url(
                "gemini-2.5-flash",
                "https://{location}-aiplatform.googleapis.com"
            ),
            "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn a_base_url_that_already_carries_a_version_keeps_only_one() {
        assert_eq!(
            url("m", "https://proxy.example.com/v1"),
            "https://proxy.example.com/v1/publishers/google/models/m:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            url("m", "https://proxy.example.com/v2beta1/x"),
            "https://proxy.example.com/v2beta1/x/publishers/google/models/m:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            url("m", "https://proxy.example.com/genai"),
            "https://proxy.example.com/genai/v1/publishers/google/models/m:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn a_version_shaped_segment_is_recognised_exactly() {
        assert!(is_version_segment("v1"));
        assert!(is_version_segment("v2"));
        assert!(is_version_segment("v1beta1"));
        assert!(is_version_segment("v1beta"));
        assert!(!is_version_segment("v"));
        assert!(!is_version_segment("v1x"));
        assert!(!is_version_segment("version1"));
    }

    #[test]
    fn a_bare_id_is_a_google_publisher_model() {
        assert_eq!(
            model_path("gemini-2.5-flash"),
            "publishers/google/models/gemini-2.5-flash"
        );
        assert_eq!(model_path("acme/thing"), "publishers/acme/models/thing");
        assert_eq!(
            model_path("publishers/acme/models/x"),
            "publishers/acme/models/x"
        );
    }

    #[test]
    fn an_unusable_key_is_no_key() {
        let with_key = |key: &str| {
            let options: GoogleVertexOptions =
                serde_json::from_str(&format!(r#"{{"apiKey":{}}}"#, json_string(key)))
                    .expect("options");
            resolve_api_key(Some(&options))
        };
        assert_eq!(with_key("abc"), Some("abc".to_string()));
        assert_eq!(with_key("  abc  "), Some("abc".to_string()));
        assert_eq!(with_key("   "), None);
        assert_eq!(with_key("gcp-vertex-credentials"), None);
        assert_eq!(with_key("<api-key>"), None);
    }

    fn json_string(text: &str) -> String {
        JsonValue::from(text.to_string()).to_json_text()
    }

    #[test]
    fn a_missing_project_and_location_each_report_themselves() {
        assert!(
            resolve_project(None)
                .unwrap_err()
                .contains("requires a project ID")
        );
        let options: GoogleVertexOptions =
            serde_json::from_str(r#"{"project":"p"}"#).expect("options");
        assert_eq!(resolve_project(Some(&options)), Ok("p".to_string()));
        assert!(
            resolve_location(Some(&options))
                .unwrap_err()
                .contains("requires a location")
        );
    }
}
