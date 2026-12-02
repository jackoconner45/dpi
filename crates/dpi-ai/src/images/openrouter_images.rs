// The OpenRouter image-generation adapter: `api/openrouter-images.ts`.
//
// Image generation over OpenRouter's *chat completions* endpoint: the prompt is one user message whose
// parts are the input's text and reference images, the model is asked for `modalities: ["image"]` (or
// `["image", "text"]` when the catalog says it also returns text), and the generated images come back
// as data URLs in `choices[0].message.images`. Nothing streams, so the whole reply is one JSON body.
//
// Two derived fields are the contract and are reproduced exactly:
//
//   * **`modalities`.** `model.output.includes("text") ? ["image","text"] : ["image"]`, i.e. it reads
//     the *catalog*, not the request. A model that can only produce images must not be asked for text,
//     and one that can produce text must be asked for both or OpenRouter picks for it.
//   * **`image_config`.** Written only when at least one hint is present
//     (`Object.keys(imageConfig).length > 0`), because an empty object is a different request.
//
// Usage is priced here rather than through `calculateCost`, because the counts need splitting first:
// OpenRouter's `prompt_tokens` *includes* the cache counts, so `input` is what is left after
// subtracting them, and `cached_tokens` is only the read count when a write count also arrived.
//
// Deliberate difference: the original assigns `responseId` unconditionally, so a non-string `id` would
// travel as a number. `AssistantImages::response_id` is `Option<String>` (the wire shape the type
// declares), so a non-string id is dropped rather than re-typed.

use std::sync::Arc;

use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::model::ImageModelOutput;
use dpi_ai_core::{
    AssistantImages, ImageContent, ImageModel, ImagesContent, ImagesContext, ImagesStopReason,
    JsNumber, TextContent, Usage, UsageCost,
};

use crate::headers::Headers;
use crate::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use crate::identity::{get_identity_headers, target_of};
use crate::images::api_registry::{ImagesError, ImagesFunction};
use crate::images::options::ImagesOptions;
use crate::images::request::ImagesRequest;
use crate::js;
use crate::retry::{Jitter, ProviderRetryOptions, TokioSleeper, retry_provider_request};

/// The api id this adapter serves.
pub const API: &str = "openrouter-images";

/// The message the original throws when no key is configured.
#[must_use]
pub fn no_api_key_message(provider: &str) -> String {
    format!("No API key for provider: {provider}")
}

/// `buildParams`: the chat-completions body an image request sends.
#[must_use]
pub fn build_params(
    model: &ImageModel,
    context: &ImagesContext,
    options: Option<&ImagesOptions>,
) -> JsonObject {
    let mut content = Vec::with_capacity(context.input.len());
    for item in &context.input {
        match item {
            ImagesContent::Text(text) => {
                let mut part = JsonObject::new();
                part.insert("type", JsonValue::from("text"));
                part.insert(
                    "text",
                    JsonValue::from(crate::mistral::sanitize_surrogates(&text.text)),
                );
                content.push(JsonValue::Object(part));
            }
            ImagesContent::Image(image) => {
                let mut url = JsonObject::new();
                url.insert(
                    "url",
                    JsonValue::from(format!("data:{};base64,{}", image.mime_type, image.data)),
                );
                let mut part = JsonObject::new();
                part.insert("type", JsonValue::from("image_url"));
                part.insert("image_url", JsonValue::Object(url));
                content.push(JsonValue::Object(part));
            }
        }
    }

    let mut image_config = JsonObject::new();
    if let Some(aspect_ratio) = options.and_then(|options| options.aspect_ratio.as_deref()) {
        image_config.insert("aspect_ratio", JsonValue::from(aspect_ratio.to_string()));
    }
    if let Some(size) = options.and_then(|options| options.size.as_deref()) {
        image_config.insert("image_size", JsonValue::from(size.to_string()));
    }

    let mut message = JsonObject::new();
    message.insert("role", JsonValue::from("user"));
    message.insert("content", JsonValue::Array(content));

    let modalities = if model.output.contains(&ImageModelOutput::Text) {
        vec![JsonValue::from("image"), JsonValue::from("text")]
    } else {
        vec![JsonValue::from("image")]
    };

    let mut params = JsonObject::new();
    params.insert("model", JsonValue::from(model.id.clone()));
    params.insert(
        "messages",
        JsonValue::Array(vec![JsonValue::Object(message)]),
    );
    params.insert("stream", JsonValue::from(false));
    params.insert("modalities", JsonValue::Array(modalities));
    if !image_config.is_empty() {
        params.insert("image_config", JsonValue::Object(image_config));
    }
    params
}

/// `<baseUrl>/chat/completions`, joined the way the SDK's `buildURL` joins it.
#[must_use]
pub fn chat_completions_url(base_url: &str) -> String {
    crate::openai_sdk::sdk_url(base_url, "/chat/completions")
}

/// `createClient`'s header set, then the SDK's own defaults merged over it.
fn build_headers(
    model: &ImageModel,
    api_key: &str,
    options: Option<&ImagesOptions>,
    runtime: Option<&dpi_ai_core::Runtime>,
) -> Headers {
    let mut headers = Headers::new();
    for (name, value) in get_identity_headers(
        &target_of(model.provider.as_str(), &model.base_url),
        options.and_then(|options| options.request.identity.as_ref()),
        runtime,
    )
    .iter()
    {
        headers.set(name, value);
    }
    if let Some(model_headers) = model.headers.as_ref() {
        for (name, value) in model_headers.iter() {
            headers.set(name, value);
        }
    }
    let overrides = options.and_then(|options| options.request.headers.as_ref());
    if let Some(overrides) = overrides {
        for (name, value) in overrides.iter_in_property_order() {
            match value {
                Some(value) => headers.set(name, value),
                None => headers.delete(name),
            }
        }
    }
    // The caller's overrides are the SDK client's `defaultHeaders`, so they are already applied
    // above and a `null` only removes a name the *adapter* set. `sdk_request_headers`'s own override
    // pass models a per-request header list instead, which would let `accept: null` remove the SDK's
    // default; measured against the real client, it does not - the per-call `Accept` is merged after
    // the default headers, so the recorded request still carries it.
    crate::openai_sdk::sdk_request_headers(
        &headers,
        api_key,
        None,
        options.and_then(|options| options.request.timeout_ms),
        runtime,
    )
}

/// The request the adapter sends, with the payload hook already applied.
pub fn build_request(
    model: &ImageModel,
    context: &ImagesContext,
    options: Option<&ImagesOptions>,
    request: &ImagesRequest,
) -> Result<HttpRequest, String> {
    let api_key = options
        .and_then(|options| options.request.api_key.as_deref())
        .filter(|key| !key.is_empty())
        .ok_or_else(|| no_api_key_message(model.provider.as_str()))?;
    let mut params = build_params(model, context, options);
    if let Some(inspect) = &request.hooks.on_payload
        && let Some(replacement) = inspect(&params)
    {
        params = replacement;
    }
    let headers = build_headers(model, api_key, options, request.runtime.as_ref());
    let mut http_request = HttpRequest::post(
        chat_completions_url(&model.base_url),
        headers.to_record(),
        JsonValue::Object(params).to_json_text(),
    );
    http_request.cancel = request.hooks.cancel.clone();
    http_request.timeout = options
        .and_then(|options| options.request.timeout_ms)
        .map(|timeout| std::time::Duration::from_secs_f64(timeout.get() / 1000.0));
    Ok(http_request)
}

/// `parseUsage`: split the cache counts out of `prompt_tokens`, then price what is left.
#[must_use]
pub fn parse_usage(raw: &JsonValue, model: &ImageModel) -> Usage {
    let prompt_tokens = number_or_zero(raw.get("prompt_tokens"));
    let details = raw.get("prompt_tokens_details");
    let reported_cached = number_or_zero(details.and_then(|details| details.get("cached_tokens")));
    let cache_write = number_or_zero(details.and_then(|details| details.get("cache_write_tokens")));
    // The reported cached count includes the writes, so the read count is what is left of it - and
    // only when a write count arrived at all.
    let cache_read = if cache_write > 0.0 {
        (reported_cached - cache_write).max(0.0)
    } else {
        reported_cached
    };
    let input = (prompt_tokens - cache_read - cache_write).max(0.0);
    let output = number_or_zero(raw.get("completion_tokens"));
    let mut cost = UsageCost {
        input: JsNumber::new(model.cost.input.get() / 1_000_000.0 * input),
        output: JsNumber::new(model.cost.output.get() / 1_000_000.0 * output),
        cache_read: JsNumber::new(model.cost.cache_read.get() / 1_000_000.0 * cache_read),
        cache_write: JsNumber::new(model.cost.cache_write.get() / 1_000_000.0 * cache_write),
        total: JsNumber::new(0.0),
        total_from_provider: None,
        extra: dpi_ai_core::Extra::new(),
    };
    cost.total = JsNumber::new(
        cost.input.get() + cost.output.get() + cost.cache_read.get() + cost.cache_write.get(),
    );
    Usage {
        input: JsNumber::new(input),
        output: JsNumber::new(output),
        cache_read: JsNumber::new(cache_read),
        cache_write: JsNumber::new(cache_write),
        cache_write1h: None,
        reasoning: None,
        total_tokens: JsNumber::new(input + output + cache_read + cache_write),
        cost,
        extra: dpi_ai_core::Extra::new(),
    }
}

/// JavaScript's `value || 0` on a numeric field, so a missing, non-numeric or zero count is zero.
fn number_or_zero(value: Option<&JsonValue>) -> f64 {
    value
        .and_then(JsonValue::as_number)
        .map_or(0.0, JsNumber::get)
}

/// `^data:([^;]+);base64,(.+)$`: the media type and payload of a data URL.
///
/// A hand-written matcher because the crate takes no regular-expression dependency. Two details of the
/// original's pattern are kept: the media type stops at the first `;` and must be non-empty, and `.`
/// excludes the four line terminators, so a payload containing a newline is not a match.
#[must_use]
pub fn parse_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let semicolon = rest.find(';')?;
    let media_type = &rest[..semicolon];
    if media_type.is_empty() {
        return None;
    }
    let data = rest[semicolon..].strip_prefix(";base64,")?;
    if data.is_empty() || data.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    Some((media_type.to_string(), data.to_string()))
}

/// The adapter as a registry value: the module's exported `generateImages`.
#[derive(Clone, Copy, Debug, Default)]
pub struct OpenRouterImages;

#[async_trait::async_trait]
impl ImagesFunction for OpenRouterImages {
    async fn generate_images(
        &self,
        model: &ImageModel,
        context: &ImagesContext,
        options: Option<&ImagesOptions>,
        request: &ImagesRequest,
    ) -> Result<AssistantImages, ImagesError> {
        Ok(generate_images(model, context, options, request).await)
    }
}

/// `generateImages`: the image request and the result it reports.
///
/// A transport failure, a rejected status and an unusable body all end as an `AssistantImages`, which
/// is what the original's `catch` does. Only the two dispatch refusals - no registered provider, and
/// a model on the wrong api - are errors here, and they come from the registry rather than from this
/// adapter.
pub async fn generate_images(
    model: &ImageModel,
    context: &ImagesContext,
    options: Option<&ImagesOptions>,
    request: &ImagesRequest,
) -> AssistantImages {
    let mut output = AssistantImages {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        output: Vec::new(),
        response_id: None,
        usage: None,
        stop_reason: ImagesStopReason::Stop,
        error_message: None,
        timestamp: JsNumber::new(request.timestamp),
        extra: dpi_ai_core::Extra::new(),
    };

    match run(model, context, options, request).await {
        Ok(body) => read_response(&body, model, &mut output),
        Err(failure) => {
            output.stop_reason = if request
                .hooks
                .cancel
                .as_ref()
                .is_some_and(dpi_ai_core::CancelToken::is_cancelled)
            {
                ImagesStopReason::Aborted
            } else {
                ImagesStopReason::Error
            };
            output.error_message = Some(failure.message());
        }
    }
    output
}

/// Why a request produced no body, in the shape the adapter reports it.
enum ImagesFailure {
    /// A non-2xx response: the status and the body the SDK would have folded into its message.
    Status {
        /// The HTTP status.
        status: u16,
        /// The body text, already read.
        body: String,
    },
    /// Anything else: no key, a transport failure, an unusable body.
    Message(String),
}

impl ImagesFailure {
    /// `formatProviderError(normalizeProviderError(error))` for the error the original would have
    /// thrown.
    ///
    /// The SDK's status message has three shapes and they decide the composed text, so each is
    /// reproduced: `<status> <message>`, `<status> <body>`, and `<status> status code (no body)`.
    fn message(&self) -> String {
        match self {
            Self::Status { status, body } => {
                let trimmed = js::trim(body);
                if trimmed.is_empty() {
                    return format!("{status} status code (no body)");
                }
                match JsonValue::parse(trimmed) {
                    Ok(parsed) => {
                        // `error.error` is what the SDK keeps, and `normalizeProviderError` stringifies
                        // it as the body: `{"message":…}` for the usual shape, `"nope"` for a string.
                        let inner = parsed.get("error").cloned().unwrap_or(parsed);
                        format!("{status}: {}", inner.to_json_text())
                    }
                    Err(_) => format!("{status} {trimmed}"),
                }
            }
            Self::Message(message) => message.clone(),
        }
    }
}

/// The request under the retry policy, returning the parsed body.
async fn run(
    model: &ImageModel,
    context: &ImagesContext,
    options: Option<&ImagesOptions>,
    request: &ImagesRequest,
) -> Result<JsonValue, ImagesFailure> {
    let http_request =
        build_request(model, context, options, request).map_err(ImagesFailure::Message)?;
    let policy = ProviderRetryOptions {
        // The SDK is invoked with `maxRetries: 0`, so the helper's default of 0 applies.
        max_retries: options
            .and_then(|options| options.request.max_retries)
            .map_or(0, |retries| {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let retries = retries.get().max(0.0) as u32;
                retries
            }),
        max_retry_delay_ms: options
            .and_then(|options| options.request.max_retry_delay_ms)
            .map(JsNumber::get),
        cancel: request.hooks.cancel.clone(),
        no_retry_statuses: Vec::new(),
    };
    let client = Arc::clone(&request.http);
    let attempt_request = http_request.clone();
    let response = retry_provider_request(
        move || {
            let client = Arc::clone(&client);
            let http_request = attempt_request.clone();
            async move { send_attempt(client.as_ref(), http_request).await }
        },
        &policy,
        &TokioSleeper,
        Jitter::Random,
        |_| {},
    )
    .await;

    let response = match response {
        Ok(response) => response,
        Err(error) => {
            // A rejected status never reaches the success path, so it is reported here: the
            // original's `onErrorResponse` is the only place its status and headers are visible.
            if let Some(observe) = &request.hooks.on_response
                && let Some(status) = error.status()
            {
                observe(&dpi_ai_core::options::ProviderResponse {
                    status: JsNumber::from(i64::from(status)),
                    headers: error.headers().map(Headers::to_record).unwrap_or_default(),
                    extra: dpi_ai_core::Extra::new(),
                });
            }
            return Err(match error {
                HttpError::Status { status, body, .. } => ImagesFailure::Status { status, body },
                HttpError::Aborted => ImagesFailure::Message("Request aborted".to_string()),
                // The SDK replaces a connection failure's reason with `Connection error.` and keeps
                // the real one in the cause chain.
                HttpError::Transport(message) => {
                    ImagesFailure::Message(format!("Connection error.: {message}"))
                }
            });
        }
    };

    let status = response.status;
    let headers = response.headers.clone();
    if let Some(observe) = &request.hooks.on_response {
        observe(&dpi_ai_core::options::ProviderResponse {
            status: JsNumber::from(i64::from(status)),
            headers: headers.to_record(),
            extra: dpi_ai_core::Extra::new(),
        });
    }
    let text = read_body_text(response).await;
    JsonValue::parse(&text)
        .map_err(|_| ImagesFailure::Message("Error reading response: malformed JSON.".to_string()))
}

/// One attempt: send, then either the response or a status error carrying its body.
async fn send_attempt(
    client: &dyn HttpClient,
    request: HttpRequest,
) -> Result<HttpResponse, HttpError> {
    let response = client.send(request).await?;
    if response.is_ok() {
        return Ok(response);
    }
    let status = response.status;
    let status_text = response.status_text.clone();
    let headers = response.headers.clone();
    let body = read_body_text(response).await;
    Err(HttpError::Status {
        status,
        status_text,
        headers,
        body,
    })
}

/// The response body, in the order the original reads it: id, usage, then the choice.
fn read_response(body: &JsonValue, model: &ImageModel, output: &mut AssistantImages) {
    if let Some(id) = body.get("id").and_then(JsonValue::as_str) {
        output.response_id = Some(id.to_string());
    }
    if let Some(usage) = body.get("usage").filter(|usage| !usage.is_null()) {
        output.usage = Some(parse_usage(usage, model));
    }
    let Some(choice) = body
        .get("choices")
        .and_then(JsonValue::as_array)
        .and_then(|choices| choices.first())
    else {
        return;
    };
    let Some(message) = choice.get("message") else {
        return;
    };
    if let Some(content) = message.get("content").and_then(JsonValue::as_str)
        && !content.is_empty()
    {
        output
            .output
            .push(ImagesContent::Text(TextContent::new(content)));
    }
    let Some(images) = message.get("images").and_then(JsonValue::as_array) else {
        return;
    };
    for image in images {
        let Some(entry) = image.get("image_url") else {
            continue;
        };
        let url = match entry {
            JsonValue::String(url) => url.as_str(),
            other => other
                .get("url")
                .and_then(JsonValue::as_str)
                .unwrap_or_default(),
        };
        if !url.starts_with("data:") {
            continue;
        }
        let Some((media_type, data)) = parse_data_url(url) else {
            continue;
        };
        output
            .output
            .push(ImagesContent::Image(ImageContent::new(data, media_type)));
    }
}

/// Reads a response body to text, which is what `response.text()` does.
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

    #[test]
    fn a_data_url_splits_into_media_type_and_payload() {
        assert_eq!(
            parse_data_url("data:image/png;base64,QUJD"),
            Some(("image/png".to_string(), "QUJD".to_string()))
        );
    }

    #[test]
    fn a_data_url_that_is_not_a_match_is_skipped() {
        // No media type, no `;base64,` marker, an empty payload, and a payload with a newline.
        assert_eq!(parse_data_url("data:;base64,QUJD"), None);
        assert_eq!(parse_data_url("data:image/png,QUJD"), None);
        assert_eq!(parse_data_url("data:image/png;base64,"), None);
        assert_eq!(parse_data_url("data:image/png;base64,QU\nJD"), None);
        assert_eq!(parse_data_url("https://example.test/i.png"), None);
    }

    #[test]
    fn usage_splits_the_cache_counts_out_of_the_prompt_total() {
        let model: ImageModel = serde_json::from_str(
            r#"{"type":"image","id":"m","name":"M","api":"openrouter-images","provider":"openrouter",
                "baseUrl":"https://example.test","input":["text"],
                "cost":{"input":1,"output":2,"cacheRead":0.5,"cacheWrite":0.75},"output":["image"]}"#,
        )
        .expect("model");
        let usage = parse_usage(
            &JsonValue::parse(
                r#"{"prompt_tokens":100,"completion_tokens":20,
                    "prompt_tokens_details":{"cached_tokens":40,"cache_write_tokens":10}}"#,
            )
            .expect("parses"),
            &model,
        );
        assert_eq!(usage.input.get(), 60.0);
        assert_eq!(usage.cache_read.get(), 30.0);
        assert_eq!(usage.cache_write.get(), 10.0);
        assert_eq!(usage.total_tokens.get(), 120.0);
        assert!((usage.cost.total.get() - 0.000_122_5).abs() < 1e-12);
    }
}
