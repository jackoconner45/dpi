// The shared classifier request path: `api/classifier-shared.ts`.
//
// The three classifier adapters differ in what they send and how they read the reply, but the request
// around it is the same one every time: a bearer `POST` of a JSON body, `onPayload` before it is sent,
// `onResponse` with the status before the body is read, a fresh timeout per attempt, the provider retry
// policy, and a status failure whose message is `<label> returned <status>` so a caller reads which
// service answered.
//
// This module is that path plus the two parsers built on it: `parseClassifierUsage`, which splits the
// cache counts out of `input_tokens` and prices the result from the catalog, and `requiredNumber`, whose
// message names the label and the field because the adapter that calls it adds no context of its own.
//
// The original's `ClassifierHttpError` (`status`, `headers`, `body`) is [`crate::http::HttpError`]:
// that enum already carries exactly those three on a failed response, and `normalizeProviderError`
// reads them.
//
// Deliberate difference: the original's per-attempt `AbortSignal.timeout` turns a timeout into
// `Request timed out after <ms>ms`. Here the deadline is `HttpRequest::timeout`, so a timed-out attempt
// reports the transport's own message. The deadline itself, and its being fresh per attempt, is
// reproduced.

use std::sync::Arc;

use dpi_ai_core::json::JsonValue;
use dpi_ai_core::{ClassifierModel, DpiDecisionOptions, JsNumber, RequestHooks, Runtime, Usage};

use crate::headers::Headers;
use crate::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use crate::identity::{get_identity_headers, target_of};
use crate::retry::{Jitter, ProviderRetryOptions, TokioSleeper, retry_provider_request};

/// `isRecord`: a plain object, not an array and not `null`.
///
/// `JsonValue` has no "plain object" distinction beyond its own variants, so the check is the variant.
#[must_use]
pub fn is_record(value: &JsonValue) -> bool {
    value.as_object().is_some()
}

/// `requiredNumber`: a finite number, or `<label> returned an invalid <field>`.
pub fn required_number(label: &str, value: Option<&JsonValue>, field: &str) -> Result<f64, String> {
    match value.and_then(JsonValue::as_number) {
        Some(number) if number.get().is_finite() => Ok(number.get()),
        _ => Err(format!("{label} returned an invalid {field}")),
    }
}

/// What one classifier call needs beyond its options: the transport, the hooks and the runtime.
///
/// The original reads `options.fetch ?? globalThis.fetch` and `options.signal`; this crate's adapters
/// take them as arguments, as everywhere else in the crate.
#[derive(Clone)]
pub struct ClassifierCall {
    /// The client the request is sent through.
    pub http: Arc<dyn HttpClient>,
    /// `onPayload`, `onResponse` and cancellation.
    pub hooks: RequestHooks,
    /// The platform description the `User-Agent` is built from.
    pub runtime: Option<Runtime>,
    /// `Date.now()` at the start of the call, in Unix milliseconds, which a result carries.
    pub timestamp: f64,
}

impl std::fmt::Debug for ClassifierCall {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClassifierCall")
            .field("hooks", &self.hooks)
            .field("runtime", &self.runtime)
            .field("timestamp", &self.timestamp)
            .finish_non_exhaustive()
    }
}

/// `requestHeaders`: identity, then the bearer credential and `content-type`, then the model's
/// headers, then the caller's.
fn request_headers(
    model: &ClassifierModel,
    api_key: &str,
    options: Option<&DpiDecisionOptions>,
    runtime: Option<&Runtime>,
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
    headers.set("authorization", &format!("Bearer {api_key}"));
    headers.set("content-type", "application/json");
    if let Some(model_headers) = model.headers.as_ref() {
        for (name, value) in model_headers.iter() {
            headers.set(name, value);
        }
    }
    if let Some(overrides) = options.and_then(|options| options.request.headers.as_ref()) {
        for (name, value) in overrides.iter_in_property_order() {
            match value {
                Some(value) => headers.set(name, value),
                None => headers.delete(name),
            }
        }
    }
    headers
}

/// The request the shared path sends, before the retry loop.
pub fn build_request(
    url: &str,
    model: &ClassifierModel,
    body: &dpi_ai_core::json::JsonObject,
    options: Option<&DpiDecisionOptions>,
    call: &ClassifierCall,
) -> Result<HttpRequest, HttpError> {
    let api_key = options
        .and_then(|options| options.request.api_key.as_deref())
        .filter(|key| !key.is_empty())
        .ok_or_else(|| {
            HttpError::Transport(format!(
                "No API key for provider: {}",
                model.provider.as_str()
            ))
        })?;
    let mut payload = body.clone();
    if let Some(inspect) = &call.hooks.on_payload
        && let Some(replacement) = inspect(&payload)
    {
        payload = replacement;
    }
    let mut request = HttpRequest::post(
        url,
        request_headers(model, api_key, options, call.runtime.as_ref()).to_record(),
        JsonValue::Object(payload).to_json_text(),
    );
    request.cancel = call.hooks.cancel.clone();
    request.timeout = options
        .and_then(|options| options.request.timeout_ms)
        .map(|timeout| std::time::Duration::from_secs_f64(timeout.get() / 1000.0));
    Ok(request)
}

/// `postClassifierRequest`: one JSON `POST` under the retry policy, returning the decoded body.
///
/// `no_retry_statuses` lists statuses that fail at once although the policy would retry them.
pub async fn post_classifier_request(
    label: &str,
    url: &str,
    model: &ClassifierModel,
    body: &dpi_ai_core::json::JsonObject,
    options: Option<&DpiDecisionOptions>,
    call: &ClassifierCall,
    no_retry_statuses: &[u16],
) -> Result<JsonValue, HttpError> {
    let request = build_request(url, model, body, options, call)?;
    let policy = ProviderRetryOptions {
        // A classifier's default is 2, where a stream adapter's is 0.
        max_retries: options
            .and_then(|options| options.request.max_retries)
            .map_or(2, |retries| {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let retries = retries.get().max(0.0) as u32;
                retries
            }),
        max_retry_delay_ms: options
            .and_then(|options| options.request.max_retry_delay_ms)
            .map(JsNumber::get),
        cancel: call.hooks.cancel.clone(),
        no_retry_statuses: no_retry_statuses.to_vec(),
    };
    let client = Arc::clone(&call.http);
    let observe = call.hooks.on_response.clone();
    let label = label.to_string();
    retry_provider_request(
        move || {
            let client = Arc::clone(&client);
            let observe = observe.clone();
            let label = label.clone();
            let request = request.clone();
            async move { attempt(client.as_ref(), request, observe.as_ref(), &label).await }
        },
        &policy,
        &TokioSleeper,
        Jitter::Random,
        |_| {},
    )
    .await
}

/// One attempt: send, report the status, refuse a non-2xx with its body, else decode.
async fn attempt(
    client: &dyn HttpClient,
    request: HttpRequest,
    observe: Option<&dpi_ai_core::options::ResponseObserver>,
    label: &str,
) -> Result<JsonValue, HttpError> {
    let response = client.send(request).await?;
    // Reported before the body is read, so a body that fails to arrive still reports its status.
    if let Some(observe) = observe {
        observe(&dpi_ai_core::options::ProviderResponse {
            status: JsNumber::from(i64::from(response.status)),
            headers: response.headers.to_record(),
            extra: Default::default(),
        });
    }
    if !response.is_ok() {
        let status = response.status;
        let headers = response.headers.clone();
        let body = read_body_text(response).await;
        // The original's `httpError` sets the message to `<label> returned <status>`; with an empty
        // body that line is the whole report.
        return Err(HttpError::Status {
            status,
            status_text: format!("{label} returned {status}"),
            headers,
            body,
        });
    }
    let text = read_body_text(response).await;
    JsonValue::parse(&text)
        .map_err(|_| HttpError::Transport("Error reading response: malformed JSON.".to_string()))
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

/// `tokenCount`: a positive finite count, or zero.
fn token_count(value: Option<&JsonValue>) -> f64 {
    match value.and_then(JsonValue::as_number) {
        Some(number) if number.get().is_finite() && number.get() > 0.0 => number.get(),
        _ => 0.0,
    }
}

/// `parseClassifierUsage`: usage from a `{input_tokens, output_tokens}` object, priced from the
/// catalog.
///
/// A missing or malformed usage object leaves the result without usage instead of failing it, because
/// the answer is what the caller asked for. `input_tokens_details.cached_tokens` and `cache_write_tokens`
/// are included in `input_tokens`, as in the Responses API, so they are split out of `input`.
#[must_use]
pub fn parse_classifier_usage(value: Option<&JsonValue>, model: &ClassifierModel) -> Option<Usage> {
    let value = value.filter(|value| is_record(value))?;
    if value.get("input_tokens").is_none() && value.get("output_tokens").is_none() {
        return None;
    }
    let total_input = token_count(value.get("input_tokens"));
    let output = token_count(value.get("output_tokens"));
    let details = value
        .get("input_tokens_details")
        .filter(|value| is_record(value));
    let cache_read =
        token_count(details.and_then(|details| details.get("cached_tokens"))).min(total_input);
    let cache_write = token_count(details.and_then(|details| details.get("cache_write_tokens")))
        .min(total_input - cache_read);
    let mut usage = Usage {
        input: JsNumber::new(total_input - cache_read - cache_write),
        output: JsNumber::new(output),
        cache_read: JsNumber::new(cache_read),
        cache_write: JsNumber::new(cache_write),
        cache_write1h: None,
        reasoning: None,
        total_tokens: JsNumber::new(total_input + output),
        cost: dpi_ai_core::UsageCost::default(),
        extra: Default::default(),
    };
    crate::models::calculate_cost_for(&model.cost, &mut usage);
    Some(usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> ClassifierModel {
        serde_json::from_str(
            r#"{"type":"classifier","id":"jev","name":"Jev","api":"typesafe-system-one",
                "provider":"typesafe","baseUrl":"https://example.test","input":["text"],
                "cost":{"input":10,"output":20,"cacheRead":1,"cacheWrite":2},
                "contextWindow":128000}"#,
        )
        .expect("model")
    }

    #[test]
    fn a_required_number_names_the_field_and_the_label() {
        assert_eq!(
            required_number("System One API", Some(&JsonValue::from("x")), "score for q"),
            Err("System One API returned an invalid score for q".to_string())
        );
        assert_eq!(
            required_number("System One API", None, "confidence for q"),
            Err("System One API returned an invalid confidence for q".to_string())
        );
        assert_eq!(
            required_number("L", Some(&JsonValue::from(0.5)), "score for q"),
            Ok(0.5)
        );
    }

    #[test]
    fn usage_splits_the_cache_counts_and_prices_them() {
        let usage = parse_classifier_usage(
            Some(
                &JsonValue::parse(
                    r#"{"input_tokens":100,"output_tokens":10,
                        "input_tokens_details":{"cached_tokens":40,"cache_write_tokens":10}}"#,
                )
                .expect("parses"),
            ),
            &model(),
        )
        .expect("usage");
        // Unlike OpenRouter's image usage, `cached_tokens` here is the read count itself: it is
        // clamped to the total input, and the write count is clamped to what is left.
        assert_eq!(usage.input.get(), 50.0);
        assert_eq!(usage.cache_read.get(), 40.0);
        assert_eq!(usage.cache_write.get(), 10.0);
        assert_eq!(usage.total_tokens.get(), 110.0);
        // 50*10 + 10*20 + 40*1 + 10*2, per million tokens.
        assert!((usage.cost.total.get() - 0.000_76).abs() < 1e-12);
    }

    #[test]
    fn usage_absent_or_without_counts_is_no_usage() {
        assert!(parse_classifier_usage(None, &model()).is_none());
        assert!(
            parse_classifier_usage(Some(&JsonValue::parse("{}").expect("parses")), &model())
                .is_none()
        );
        assert!(
            parse_classifier_usage(
                Some(&JsonValue::parse(r#"{"total":5}"#).expect("parses")),
                &model()
            )
            .is_none()
        );
    }

    #[test]
    fn a_cache_write_larger_than_the_total_input_is_clamped() {
        let usage = parse_classifier_usage(
            Some(
                &JsonValue::parse(
                    r#"{"input_tokens":10,"output_tokens":0,
                        "input_tokens_details":{"cached_tokens":2,"cache_write_tokens":6}}"#,
                )
                .expect("parses"),
            ),
            &model(),
        )
        .expect("usage");
        assert_eq!(usage.cache_read.get(), 2.0);
        assert_eq!(usage.cache_write.get(), 6.0);
        assert_eq!(usage.input.get(), 2.0);
    }
}
