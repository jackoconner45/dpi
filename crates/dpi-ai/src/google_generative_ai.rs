// The Gemini adapter: Google's Generative Language API.
//
// `api/google-generative-ai.ts` is a thin shell around `api/google-shared.ts`: it resolves the
// endpoint, builds the credential headers, assembles `{model, contents, config}` and hands the whole
// thing to `@google/genai`. The SDK then copies that object through its `*ToMldev` converters, which
// is why the request body is built here member by member rather than by serialising a struct - see
// [`crate::google_shared`] for the member orders that fixes.
//
// ## The request
//
// ```text
// POST <baseUrl>/[v1/]models/<model>:streamGenerateContent?alt=sse
// content-type: application/json
// user-agent: <identity>
// x-goog-api-client: google-genai-sdk/3.6.1 gl-node/<version>
// x-goog-api-key: ***
// [caller headers]
//
// {"contents":[…],"systemInstruction":…,"tools":…,"toolConfig":…,"generationConfig":{…}}
// ```
//
// The version segment is the one thing the base URL decides. The adapter sets `apiVersion = ""` on the
// SDK client because it assumes `model.baseUrl` already carries the version path, so a model with a
// base URL sends `<baseUrl>/models/...` and only a model without one falls back to the SDK default
// `https://generativelanguage.googleapis.com/v1`. Both shapes are recorded.
//
// ## Why `automaticContinuation` is not implemented
//
// `buildParams` sets `automaticContinuation: false`. The SDK's continuation resumes a stream inside a
// single `generateContentStream` call by issuing more requests, which would hide requests from the
// caller and from the retry policy. With it off, a `CONTINUATION` finish reason reaches this adapter
// as any other finish and maps to `"length"`.
//
// ## The response
//
// SSE, framed by [`crate::google_shared::read_stream`] with the SDK's own delimiter rules, then turned
// into text, thinking and tool-call blocks. Gemini sends `functionCall` arguments already parsed, so a
// tool call is one whole event triple rather than a stream of deltas.

use std::sync::Arc;

use dpi_ai_core::json::JsonValue;
use dpi_ai_core::model::Model;
use dpi_ai_core::provider_options::{GoogleThinking, GoogleToolChoice};
use dpi_ai_core::stream::{AssistantMessageEventStream, ErrorReason, StreamTiming};
use dpi_ai_core::{
    AssistantMessageEvent, Context, Extra, GoogleOptions, JsNumber, RequestHooks, Runtime,
    StopReason,
};

use crate::clock::Clock;
use crate::google_shared::{
    self, GoogleStreamState, Wire, get_google_budget, resolve_google_thinking_level,
    uses_google_thinking_level,
};
use crate::headers::Headers;
use crate::http::HttpClient;
use crate::identity::{get_identity_headers, target_of};
use crate::models::{as_model_thinking_level, build_base_options, clamp_thinking_level};

/// The wire name of this API, as `Model.api` carries it.
pub const API: &str = "google-generative-ai";

/// The prefix a blocked-prompt message carries.
pub const PROVIDER_NAME: &str = "Google";

/// The SDK's default endpoint, used when the model names none.
const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";
/// The SDK's default API version, appended only when the model names no base URL.
const DEFAULT_API_VERSION: &str = "v1";
/// `LIBRARY_LABEL`: the SDK name and version, fixed by the pinned dependency.
const LIBRARY_LABEL: &str = "google-genai-sdk/3.6.1";
/// `LANGUAGE_LABEL_PREFIX`: the SDK's own label for the runtime.
const LANGUAGE_LABEL_PREFIX: &str = "gl-node/";

/// Everything one request needs besides the model, the context and the options.
#[derive(Clone)]
pub struct GoogleRequest {
    /// The client to send through.
    pub http: Arc<dyn HttpClient>,
    /// The clock for the message timestamp and the derived tool-call ids.
    pub clock: Clock,
    /// The caller's hooks.
    pub hooks: RequestHooks,
    /// The runtime description for a detailed `User-Agent` and the SDK's language label.
    pub runtime: Option<Runtime>,
}

impl std::fmt::Debug for GoogleRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GoogleRequest")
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
    options: Option<&GoogleOptions>,
    request: &GoogleRequest,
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
        if let Err(failure) = match built {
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
        } {
            // The original's catch block: the partial response becomes the error message, so the
            // content and usage a failed turn produced are still visible to the caller.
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

/// `streamSimple`: the neutral options mapped onto the Gemini thinking config.
///
/// A level-based model is sent a `thinkingLevel`; a budget model a `thinkingBudget` derived from the
/// level. Getting that backwards sends a budget to a model that ignores it, or a level a model cannot
/// parse.
pub fn simple_options(
    model: &Model,
    options: &dpi_ai_core::SimpleStreamOptions,
    api_key: Option<String>,
    estimated_input_tokens: f64,
) -> Result<GoogleOptions, String> {
    let base = build_base_options(model, estimated_input_tokens, Some(options), api_key);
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
    let base_options = |thinking: Option<GoogleThinking>| GoogleOptions {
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
    options: Option<&GoogleOptions>,
    clock: Clock,
    runtime: Option<&Runtime>,
) -> Result<crate::http::HttpRequest, String> {
    let api_key = options
        .and_then(|options| options.api_key.clone())
        .ok_or_else(|| format!("No API key for provider: {}", model.provider.as_str()))?;
    // The SDK rejects these outright rather than letting them reach a path.
    if model.id.contains("..") || model.id.contains('?') || model.id.contains('&') {
        return Err("invalid model parameter".to_string());
    }
    let parts = google_shared::RequestParts {
        temperature: options.and_then(|options| options.temperature),
        max_tokens: options.and_then(|options| options.max_tokens),
        tool_choice: options
            .and_then(|options| options.tool_choice)
            .map(tool_choice_name),
        thinking: options.and_then(|options| options.thinking.as_ref()),
    };
    let body = google_shared::build_body(model, context, &parts, Wire::Mldev, clock)?;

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

/// `toolChoice` as the string the shared layer maps.
fn tool_choice_name(choice: GoogleToolChoice) -> &'static str {
    match choice {
        GoogleToolChoice::Auto => "auto",
        GoogleToolChoice::None => "none",
        GoogleToolChoice::Any => "any",
    }
}

/// `<baseUrl>/[version/]models/<id>:streamGenerateContent?alt=sse`.
///
/// `apiVersion` is `""` whenever the model names a base URL, because the adapter assumes that URL
/// already carries its version path. Only the fallback endpoint appends the SDK's default `v1`.
#[must_use]
pub fn stream_url(model: &Model) -> String {
    let trimmed = model.base_url.trim_end_matches('/');
    let (base, version) = if trimmed.is_empty() {
        (DEFAULT_BASE_URL, DEFAULT_API_VERSION)
    } else {
        (trimmed, "")
    };
    let path = model_path(&model.id);
    let joined = if version.is_empty() {
        format!("{base}/{path}")
    } else {
        format!("{base}/{version}/{path}")
    };
    format!("{joined}:streamGenerateContent?alt=sse")
}

/// `tModel` for the Gemini API: an id is a path, prefixed unless it already names a resource.
fn model_path(id: &str) -> String {
    if id.starts_with("models/") || id.starts_with("tunedModels/") {
        id.to_string()
    } else {
        format!("models/{id}")
    }
}

/// The header record the SDK sends.
///
/// `content-type`, `x-goog-api-client` and `x-goog-api-key` are written last because the SDK sets them
/// on the request after merging `httpOptions.headers`, so a caller cannot replace them; `user-agent`
/// comes from the identity and the SDK leaves an existing one alone, which is why a caller *can*
/// replace it.
fn build_headers(
    model: &Model,
    options: Option<&GoogleOptions>,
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
    // `userAgentExtra` is `gl-node/<process.version>`; a host without a Node version has no runtime
    // label to name, so the SDK label stands alone.
    match runtime.and_then(|runtime| runtime.runtime.as_ref()) {
        Some((_, version)) => format!("{LIBRARY_LABEL} {LANGUAGE_LABEL_PREFIX}{version}"),
        None => LIBRARY_LABEL.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FixedClock;

    fn model(id: &str, base_url: &str) -> Model {
        serde_json::from_str(&format!(
            r#"{{"id":"{id}","name":"G","api":"google-generative-ai","provider":"google",
                "baseUrl":"{base_url}","input":["text","image"],
                "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
                "reasoning":true,"contextWindow":1000,"maxTokens":100}}"#
        ))
        .expect("model")
    }

    #[test]
    fn the_version_segment_comes_from_the_base_url() {
        assert_eq!(
            stream_url(&model(
                "gemini-2.5-flash",
                "https://generativelanguage.googleapis.com"
            )),
            "https://generativelanguage.googleapis.com/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            stream_url(&model(
                "gemini-2.5-flash",
                "https://proxy.example.com/genai"
            )),
            "https://proxy.example.com/genai/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        // Only the fallback endpoint appends the SDK's default version.
        assert_eq!(
            stream_url(&model("gemini-2.5-flash", "")),
            "https://generativelanguage.googleapis.com/v1/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn a_tuned_model_keeps_its_own_prefix() {
        assert_eq!(model_path("tunedModels/abc"), "tunedModels/abc");
        assert_eq!(model_path("models/abc"), "models/abc");
        assert_eq!(model_path("abc"), "models/abc");
    }

    #[test]
    fn a_request_with_no_settings_still_carries_an_empty_generation_config() {
        let model = model("gemini-2.5-flash", "https://x");
        let context: Context = serde_json::from_str(r#"{"messages":[]}"#).expect("context");
        let body = google_shared::build_body(
            &model,
            &context,
            &crate::google_shared::RequestParts {
                temperature: None,
                max_tokens: None,
                tool_choice: None,
                thinking: None,
            },
            Wire::Mldev,
            FixedClock::new(1_731_000_000_000.0).clock(),
        )
        .expect("a body");
        assert_eq!(
            JsonValue::Object(body).to_json_text(),
            r#"{"contents":[],"generationConfig":{}}"#
        );
    }
}
