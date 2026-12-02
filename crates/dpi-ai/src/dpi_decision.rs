// The pi-decision adapter: `api/pi-decision.ts`.
//
// dpi's own decision protocol. One POST of `{model, context, options?}` to
// `<baseUrl>/decision`, and a `200` is a whole `{answers, usage?, responseId?}`: there is no
// streaming, so a result is always complete and a failure is still a `ClassifierResult` with
// `stopReason: "error"` and a message, never a thrown error.
//
// The valuable half is the validation, because a classifier backend is a service that can answer
// badly. Every rule below was measured by driving the original with a malformed reply rather than
// inferred from the source:
//
//     unknown choice       -> dpi Decision returned unknown choice "nope" for s
//     out-of-range score   -> dpi Decision returned out-of-range score for q: 3
//     probability > 1      -> dpi Decision returned out-of-range probability for s.good: 1.5
//     missing answer       -> dpi Decision did not return an answer for s
//     image unsupported    -> dpi Decision model cls-1 does not support image input
//
// The body, also measured, for `baseUrl = "https://gw.example/v1/"` (the trailing slash is dropped)
// and `sessionId = "s9"`:
//
//     URL  https://gw.example/v1/decision
//     {"model":"cls-1","context":{"state":…,"questions":…},"options":{"sessionId":"s9"}}
//
// A score's upper bound is `criteria.len() - 1`, not the criteria count: a two-criteria question
// scores 0 or 1.

use dpi_ai_core::json::{JsonObject, JsonValue, OrderedMap};

use crate::error_body::{format_provider_error, normalize_provider_error};
use crate::headers::Headers;
use crate::http::{HttpClient, HttpError, HttpRequest, HttpResponse};
use crate::identity::{get_identity_headers, target_of};
use crate::retry::{Jitter, ProviderRetryOptions, TokioSleeper, retry_provider_request};
use dpi_ai_core::RequestHooks;
use dpi_ai_core::options::ProviderResponse;
use dpi_ai_core::{
    ClassifierAnswer, ClassifierBoolAnswer, ClassifierChoiceAnswer, ClassifierContext,
    ClassifierModel, ClassifierQuestion, ClassifierResult, ClassifierScoreAnswer,
    ClassifierStopReason, DpiDecisionOptions, JsNumber, Usage, UsageCost,
};

/// Everything one classifier request needs besides the model, the context and the options.
#[derive(Clone)]
pub struct ClassifierRequest {
    /// The client to send through.
    pub http: std::sync::Arc<dyn HttpClient>,
    /// The caller's hooks: cancellation, `onPayload`, `onResponse`.
    pub hooks: RequestHooks,
    /// The runtime description the `User-Agent` reads.
    pub runtime: Option<dpi_ai_core::Runtime>,
    /// The clock for a result's timestamp.
    pub timestamp: f64,
}

/// The label every message carries.
const LABEL: &str = "dpi Decision";

/// `pi-decision`.
const API: &str = "pi-decision";

/// A failure the protocol reports as a message rather than an error type.
pub type DecisionError = String;

/// A number as an `f64`, which is what the original's `typeof value === "number"` guards.
fn as_f64(value: &JsonValue) -> Option<f64> {
    value.as_number().map(JsNumber::get)
}

/// `requiredNumber`: a finite number, or the field's error.
fn required_number(value: Option<&JsonValue>, field: &str) -> Result<f64, DecisionError> {
    match value.and_then(as_f64) {
        Some(number) if number.is_finite() => Ok(number),
        _ => Err(format!("{LABEL} returned an invalid {field}")),
    }
}

/// `requiredUnitInterval`: a number in `[0, 1]`.
fn required_unit_interval(value: Option<&JsonValue>, field: &str) -> Result<f64, DecisionError> {
    let number = required_number(value, field)?;
    if !(0.0..=1.0).contains(&number) {
        return Err(format!("{LABEL} returned out-of-range {field}: {number}"));
    }
    Ok(number)
}

/// `finiteNonNegative`: a finite number at least zero, else zero.
fn finite_non_negative(value: Option<&JsonValue>) -> f64 {
    match value.and_then(as_f64) {
        Some(number) if number.is_finite() && number >= 0.0 => number,
        _ => 0.0,
    }
}

/// `parseUsage`: the reported counts, priced from the catalog unless the service bills its own.
fn parse_usage(value: Option<&JsonValue>) -> Option<Usage> {
    let object = value.and_then(JsonValue::as_object)?;
    let has_counts =
        object.get("input").map(as_f64).is_some() || object.get("output").map(as_f64).is_some();
    if !has_counts {
        return None;
    }
    let input = finite_non_negative(object.get("input"));
    let output = finite_non_negative(object.get("output"));
    let cache_read = finite_non_negative(object.get("cacheRead"));
    let cache_write = finite_non_negative(object.get("cacheWrite"));
    let total_tokens = match object.get("totalTokens").and_then(as_f64) {
        Some(total) if total.is_finite() && total >= 0.0 => total,
        _ => input + output + cache_read + cache_write,
    };
    let mut usage = Usage {
        input: JsNumber::new(input),
        output: JsNumber::new(output),
        cache_read: JsNumber::new(cache_read),
        cache_write: JsNumber::new(cache_write),
        cache_write1h: None,
        reasoning: None,
        total_tokens: JsNumber::new(total_tokens),
        cost: UsageCost::default(),
        extra: Default::default(),
    };
    // The service's own bill wins when it reports one; otherwise the catalog prices it.
    let billed = object
        .get("cost")
        .and_then(JsonValue::as_object)
        .filter(|cost| {
            cost.get("total")
                .and_then(as_f64)
                .is_some_and(f64::is_finite)
        });
    if let Some(cost) = billed {
        usage.cost = UsageCost {
            input: JsNumber::new(finite_non_negative(cost.get("input"))),
            output: JsNumber::new(finite_non_negative(cost.get("output"))),
            cache_read: JsNumber::new(finite_non_negative(cost.get("cacheRead"))),
            cache_write: JsNumber::new(finite_non_negative(cost.get("cacheWrite"))),
            total: JsNumber::new(finite_non_negative(cost.get("total"))),
            total_from_provider: cost.get("totalFromProvider").and_then(JsonValue::as_bool),
            extra: Default::default(),
        };
    }
    Some(usage)
}

/// `parseProbabilities`: the distribution, refused if it names a criterion the question does not.
fn parse_probabilities(
    value: Option<&JsonValue>,
    id: &str,
    criteria: &OrderedMap<String>,
) -> Result<OrderedMap<JsNumber>, DecisionError> {
    let Some(object) = value.and_then(JsonValue::as_object) else {
        return Err(format!("{LABEL} returned invalid probabilities for {id}"));
    };
    let mut probabilities = OrderedMap::new();
    for (choice, probability) in object.iter() {
        if criteria.get(choice).is_none() {
            return Err(format!(
                "{LABEL} returned unknown choice \"{choice}\" in probabilities for {id}"
            ));
        }
        let interval =
            required_unit_interval(Some(probability), &format!("probability for {id}.{choice}"))?;
        probabilities.insert(choice, JsNumber::new(interval));
    }
    Ok(probabilities)
}

/// `parseAnswer`: one answer, checked against the question it answers.
fn parse_answer(
    id: &str,
    question: &ClassifierQuestion,
    answer: &JsonValue,
) -> Result<ClassifierAnswer, DecisionError> {
    let Some(object) = answer.as_object() else {
        return Err(format!("{LABEL} returned an invalid answer for {id}"));
    };
    match question {
        ClassifierQuestion::Choice(asked) => {
            let choice = object
                .get("type")
                .and_then(JsonValue::as_str)
                .filter(|tag| *tag == "choice")
                .and_then(|_| object.get("choice"))
                .and_then(JsonValue::as_str);
            let Some(choice) = choice else {
                return Err(format!("{LABEL} did not return a choice answer for {id}"));
            };
            if asked.criteria.get(choice).is_none() {
                return Err(format!(
                    "{LABEL} returned unknown choice \"{choice}\" for {id}"
                ));
            }
            Ok(ClassifierAnswer::Choice(ClassifierChoiceAnswer {
                choice: choice.to_string(),
                probabilities: parse_probabilities(
                    object.get("probabilities"),
                    id,
                    &asked.criteria,
                )?,
                confidence: JsNumber::new(required_unit_interval(
                    object.get("confidence"),
                    &format!("confidence for {id}"),
                )?),
                extra: Default::default(),
            }))
        }
        ClassifierQuestion::Score(asked) => {
            let is_score = object
                .get("type")
                .and_then(JsonValue::as_str)
                .is_some_and(|tag| tag == "score");
            if !is_score {
                return Err(format!("{LABEL} did not return a score answer for {id}"));
            }
            let score = required_number(object.get("score"), &format!("score for {id}"))?;
            // `max(0, criteria.len() - 1)`: two criteria score 0 or 1, not 0..=2.
            let max_score = (asked.criteria.len().saturating_sub(1)) as f64;
            if score < 0.0 || score > max_score {
                return Err(format!(
                    "{LABEL} returned out-of-range score for {id}: {score}"
                ));
            }
            Ok(ClassifierAnswer::Score(ClassifierScoreAnswer {
                score: JsNumber::new(score),
                confidence: JsNumber::new(required_unit_interval(
                    object.get("confidence"),
                    &format!("confidence for {id}"),
                )?),
                extra: Default::default(),
            }))
        }
        ClassifierQuestion::Bool(_) => {
            let is_bool = object
                .get("type")
                .and_then(JsonValue::as_str)
                .is_some_and(|tag| tag == "bool");
            if !is_bool {
                return Err(format!("{LABEL} did not return a bool answer for {id}"));
            }
            Ok(ClassifierAnswer::Bool(ClassifierBoolAnswer {
                probability: JsNumber::new(required_unit_interval(
                    object.get("probability"),
                    &format!("probability for {id}"),
                )?),
                extra: Default::default(),
            }))
        }
    }
}

/// `parseAnswers`: every question answered, in the order it was asked.
fn parse_answers(
    value: Option<&JsonValue>,
    context: &ClassifierContext,
) -> Result<OrderedMap<ClassifierAnswer>, DecisionError> {
    let Some(object) = value.and_then(JsonValue::as_object) else {
        return Err(format!("{LABEL} returned an unexpected response"));
    };
    let mut answers = OrderedMap::new();
    for (id, question) in context.questions.iter() {
        let Some(answer) = object.get(id) else {
            return Err(format!("{LABEL} did not return an answer for {id}"));
        };
        answers.insert(id, parse_answer(id, question, answer)?);
    }
    Ok(answers)
}

/// A question as JSON, in the original's declaration order.
///
/// `serde_json::to_value` is not usable here: this workspace has no `preserve_order`, so it returns
/// a sorted map and the body would carry `criteria` before `type`. Member order is part of the wire
/// contract - the recorded body from the original starts each question with `type` - so the object
/// is built by hand.
fn question_to_json(question: &ClassifierQuestion) -> JsonValue {
    let mut object = JsonObject::new();
    match question {
        ClassifierQuestion::Choice(asked) => {
            object.insert("type", JsonValue::from("choice"));
            object.insert("instructions", JsonValue::from(asked.instructions.clone()));
            object.insert(
                "criteria",
                JsonValue::Object({
                    let mut criteria = JsonObject::new();
                    for (name, meaning) in asked.criteria.iter() {
                        criteria.insert(name, JsonValue::from(meaning.clone()));
                    }
                    criteria
                }),
            );
        }
        ClassifierQuestion::Score(asked) => {
            object.insert("type", JsonValue::from("score"));
            object.insert("instructions", JsonValue::from(asked.instructions.clone()));
            object.insert(
                "criteria",
                JsonValue::Array(
                    asked
                        .criteria
                        .iter()
                        .cloned()
                        .map(JsonValue::from)
                        .collect(),
                ),
            );
        }
        ClassifierQuestion::Bool(asked) => {
            object.insert("type", JsonValue::from("bool"));
            object.insert("instructions", JsonValue::from(asked.instructions.clone()));
            let mut criteria = JsonObject::new();
            criteria.insert("true", JsonValue::from(asked.criteria.true_label.clone()));
            criteria.insert("false", JsonValue::from(asked.criteria.false_label.clone()));
            object.insert("criteria", JsonValue::Object(criteria));
        }
    }
    JsonValue::Object(object)
}

/// An image as JSON, in the declaration order `type`, `data`, `mediaType`.
fn image_to_json(image: &dpi_ai_core::ClassifierImage) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("type", JsonValue::from(image.block_type.clone()));
    object.insert("data", JsonValue::from(image.data.clone()));
    object.insert("mediaType", JsonValue::from(image.media_type.clone()));
    JsonValue::Object(object)
}

/// `finiteNonNegative` over a model's `input`: whether images may be sent.
fn model_accepts_images(model: &ClassifierModel) -> bool {
    model
        .input
        .iter()
        .any(|modality| matches!(modality, dpi_ai_core::ModelInputModality::Image))
}

/// Checks a request can be made at all: the API matches, and the model accepts images if any were
/// given. Separate from sending so the refusal is testable without a transport.
pub fn check_request(
    model: &ClassifierModel,
    context: &ClassifierContext,
) -> Result<(), DecisionError> {
    let api = model.api.as_str();
    if api != API {
        return Err(format!("Unsupported classifier API: {api}"));
    }
    let has_images = context
        .images
        .as_ref()
        .is_some_and(|images| !images.is_empty());
    if has_images && !model_accepts_images(model) {
        return Err(format!(
            "{LABEL} model {} does not support image input",
            model.id
        ));
    }
    Ok(())
}

/// The request URL: the base with its trailing slashes dropped, then `/decision`.
#[must_use]
pub fn request_url(base_url: &str) -> String {
    format!("{}/decision", base_url.trim_end_matches('/'))
}

/// The request body, in the original's member order.
///
/// `images` appears only when there are some, and `options` only when a session id was given, so an
/// absent one is omitted rather than written as `null`.
#[must_use]
pub fn request_body(
    model: &ClassifierModel,
    context: &ClassifierContext,
    session_id: Option<&str>,
) -> JsonObject {
    let mut sent_context = JsonObject::new();
    sent_context.insert("state", JsonValue::Object(context.state.clone()));
    if let Some(images) = context.images.as_ref().filter(|images| !images.is_empty()) {
        let rendered: Vec<JsonValue> = images.iter().map(image_to_json).collect();
        sent_context.insert("images", JsonValue::Array(rendered));
    }
    let questions: Vec<(String, JsonValue)> = context
        .questions
        .iter()
        .map(|(id, question)| (id.to_string(), question_to_json(question)))
        .collect();
    let mut question_object = JsonObject::new();
    for (id, value) in questions {
        question_object.insert(id, value);
    }
    sent_context.insert("questions", JsonValue::Object(question_object));

    let mut body = JsonObject::new();
    body.insert("model", JsonValue::from(model.id.clone()));
    body.insert("context", JsonValue::Object(sent_context));
    if let Some(session_id) = session_id {
        let mut options = JsonObject::new();
        options.insert("sessionId", JsonValue::from(session_id.to_string()));
        body.insert("options", JsonValue::Object(options));
    }
    body
}

/// The request the adapter sends, for a caller that preflights one and for the oracle's recording.
///
/// The header record is the adapter's own contribution - identity, then the bearer credential and
/// `content-type`, then the model's headers, then the caller's - measured as
/// `{"User-Agent":…,"authorization":"Bearer k","content-type":"application/json"}`.
pub fn build_http_request(
    model: &ClassifierModel,
    _context: &ClassifierContext,
    options: Option<&DpiDecisionOptions>,
    payload: &JsonObject,
    identity: Option<&dpi_ai_core::ClientIdentity>,
    runtime: Option<&dpi_ai_core::Runtime>,
) -> HttpRequest {
    build_http_request_at(
        model,
        options,
        payload,
        identity,
        runtime,
        &request_url(&model.base_url),
    )
}

/// The request for an endpoint path the caller supplies, so a sibling adapter with a different path
/// shares this code rather than copying it.
pub fn build_http_request_at(
    model: &ClassifierModel,
    options: Option<&DpiDecisionOptions>,
    payload: &JsonObject,
    identity: Option<&dpi_ai_core::ClientIdentity>,
    runtime: Option<&dpi_ai_core::Runtime>,
    url: &str,
) -> HttpRequest {
    let api_key = options
        .and_then(|options| options.request.api_key.as_deref())
        .unwrap_or_default();
    let mut headers = Headers::new();
    for (name, value) in get_identity_headers(
        &target_of(model.provider.as_str(), &model.base_url),
        identity,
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
        for (name, value) in overrides.iter() {
            match value {
                Some(value) => headers.set(name, value),
                None => headers.delete(name),
            }
        }
    }
    HttpRequest::post(
        url,
        headers.to_record(),
        JsonValue::Object(payload.clone()).to_json_text(),
    )
}

/// `postClassifierRequest`: one JSON POST under the retry policy, returning the decoded body.
///
/// The `onResponse` hook fires *before* the body is read, so a body that never arrives still reports
/// its status - which is why the report sits between the send and the status check here too.
pub async fn post_classifier_request(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: Option<&DpiDecisionOptions>,
    payload: &JsonObject,
    request: &ClassifierRequest,
) -> Result<JsonValue, HttpError> {
    post_classifier_request_with(model, context, options, payload, request, &[]).await
}

/// `postClassifierRequest` with statuses that fail at once, which `openai-decisions` needs for 504.
pub async fn post_classifier_request_with(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: Option<&DpiDecisionOptions>,
    payload: &JsonObject,
    request: &ClassifierRequest,
    no_retry_statuses: &[u16],
) -> Result<JsonValue, HttpError> {
    post_classifier_request_at(
        model,
        context,
        options,
        payload,
        request,
        no_retry_statuses,
        &request_url(&model.base_url),
    )
    .await
}

/// [`post_classifier_request_with`] at a URL the caller supplies.
pub async fn post_classifier_request_at(
    model: &ClassifierModel,
    _context: &ClassifierContext,
    options: Option<&DpiDecisionOptions>,
    payload: &JsonObject,
    request: &ClassifierRequest,
    no_retry_statuses: &[u16],
    url: &str,
) -> Result<JsonValue, HttpError> {
    let Some(api_key) = options.and_then(|options| options.request.api_key.as_deref()) else {
        return Err(HttpError::Transport(format!(
            "No API key for provider: {}",
            model.provider
        )));
    };
    let http_request = build_http_request_at(
        model,
        options,
        payload,
        options.and_then(|options| options.request.identity.as_ref()),
        request.runtime.as_ref(),
        url,
    );
    let policy = ProviderRetryOptions {
        // The classifier's default is 2, where a stream adapter's is 0.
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
        cancel: request.hooks.cancel.clone(),
        no_retry_statuses: no_retry_statuses.to_vec(),
    };
    let timeout = options
        .and_then(|options| options.request.timeout_ms)
        .map(|timeout| std::time::Duration::from_secs_f64(timeout.get() / 1000.0));
    let _ = api_key;
    let client = request.http.clone();
    // A fresh timeout per attempt: the original builds `AbortSignal.timeout` inside the retry
    // callback, so a slow first attempt does not consume the second's budget.
    let attempts = policy.clone();
    let mut attempt_request = http_request;
    attempt_request.timeout = timeout;
    retry_provider_request(
        move || {
            let client = client.clone();
            let attempt = attempt_request.clone();
            async move { classify_attempt(&client, attempt, request).await }
        },
        &attempts,
        &TokioSleeper,
        Jitter::Random,
        |_| {},
    )
    .await
}

/// One attempt: send, report the status, refuse a non-2xx with the body, else decode.
async fn classify_attempt(
    client: &std::sync::Arc<dyn HttpClient>,
    request: HttpRequest,
    context: &ClassifierRequest,
) -> Result<JsonValue, HttpError> {
    let response = client.send(request).await?;
    // Reported before the body is read, so a body that fails to arrive still reports its status.
    if let Some(observe) = &context.hooks.on_response {
        observe(&ProviderResponse {
            status: JsNumber::from(i64::from(response.status)),
            headers: response.headers.to_record(),
            extra: Default::default(),
        });
    }
    if !response.is_ok() {
        let status = response.status;
        let headers = response.headers.clone();
        let body = read_body_text(response).await;
        // The original's `httpError` sets the message to `${label} returned ${status}`, and
        // `statusText` is never what a caller sees: with an empty body that line is the whole
        // report, measured as "dpi Decision error (429): dpi Decision returned 429".
        return Err(HttpError::Status {
            status,
            status_text: format!("{LABEL} returned {status}"),
            headers,
            body,
        });
    }
    let text = read_body_text(response).await;
    JsonValue::parse(&text)
        .map_err(|_| HttpError::Transport("Error reading response: malformed JSON.".to_string()))
}

async fn read_body_text(response: HttpResponse) -> String {
    let mut body = response.body;
    let mut text = Vec::new();
    while let Some(chunk) = body.recv().await {
        match chunk {
            Ok(chunk) => text.extend_from_slice(&chunk),
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&text).into_owned()
}

/// A `classify` bound to one transport, as the provider registry holds it.
///
/// The request is stamped per call: the result carries the time the call started, not the time the
/// provider was registered.
#[must_use]
pub fn classify_member(request: ClassifierRequest) -> crate::provider_registry::ClassifyMember {
    std::sync::Arc::new(move |model, context, options| {
        let mut request = request.clone();
        request.timestamp = now_millis();
        let model = model.clone();
        let context = context.clone();
        Box::pin(async move { classify(&model, &context, options.as_ref(), &request).await })
            as std::pin::Pin<Box<dyn std::future::Future<Output = ClassifierResult> + Send>>
    })
}

/// The wall clock in milliseconds, matching `Date.now()`.
fn now_millis() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}

/// `classify`: the whole call - validate, send, parse - as one result.
///
/// A failure is a `ClassifierResult` with `stopReason: "error"` (or `"aborted"` when the caller
/// cancelled) and the composed message, never a thrown error, because the original catches and
/// returns. The messages were measured; see the module comment.
pub async fn classify(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: Option<&DpiDecisionOptions>,
    request: &ClassifierRequest,
) -> ClassifierResult {
    let started = request.timestamp;
    let base =
        |answers: OrderedMap<ClassifierAnswer>, stop: ClassifierStopReason| ClassifierResult {
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            answers,
            usage: None,
            response_id: None,
            stop_reason: stop,
            error_message: None,
            timestamp: JsNumber::new(started),
            extra: Default::default(),
        };

    let aborted = request
        .hooks
        .cancel
        .as_ref()
        .is_some_and(dpi_ai_core::CancelToken::is_cancelled);

    let fail = |message: String| {
        let mut result = base(
            OrderedMap::new(),
            if aborted {
                ClassifierStopReason::Aborted
            } else {
                ClassifierStopReason::Error
            },
        );
        result.error_message = Some(message);
        result
    };

    if let Err(message) = check_request(model, context) {
        return fail(message);
    }
    let session_id = options.and_then(|options| options.session_id.as_deref());
    let mut payload = request_body(model, context, session_id);
    if let Some(inspect) = &request.hooks.on_payload
        && let Some(replacement) = inspect(&payload)
    {
        payload = replacement;
    }
    let body = match post_classifier_request(model, context, options, &payload, request).await {
        Ok(body) => body,
        Err(error) => {
            return fail(format_provider_error(
                &normalize_provider_error(&error),
                Some(&format!("{LABEL} error")),
            ));
        }
    };
    match parse_response(&body, context) {
        Ok(parsed) => {
            let mut result = base(parsed.answers, ClassifierStopReason::Stop);
            result.usage = parsed.usage;
            result.response_id = parsed.response_id;
            result
        }
        Err(message) => fail(message),
    }
}

/// `parseResponse`: a `200` body as a result, or the refusal that makes it a failure.
///
/// Returns the answers, usage and response id separately because the caller assigns them onto a
/// result it built earlier, as the original does.
pub struct ParsedDecision {
    /// The answers, one per question.
    pub answers: OrderedMap<ClassifierAnswer>,
    /// The usage, when the service reported counts.
    pub usage: Option<Usage>,
    /// The service's response id, when it reported a non-empty one.
    pub response_id: Option<String>,
}

/// `parseResponse` for a decoded `200` body.
pub fn parse_response(
    body: &JsonValue,
    context: &ClassifierContext,
) -> Result<ParsedDecision, DecisionError> {
    if body.as_object().is_none() {
        return Err(format!("{LABEL} returned an unexpected response"));
    }
    let response_id = body
        .get("responseId")
        .and_then(JsonValue::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let usage = parse_usage(body.get("usage"));
    let answers = parse_answers(body.get("answers"), context)?;
    Ok(ParsedDecision {
        answers,
        usage,
        response_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::{ClassifierChoiceQuestion, ModelInputModality};

    fn model() -> ClassifierModel {
        let text = r#"{"type":"classifier","id":"cls-1","name":"C","api":"pi-decision",
            "provider":"dpi","baseUrl":"https://gw.example/v1/","input":["text","image"],
            "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0.2},
            "contextWindow":8000}"#;
        serde_json::from_str(text).expect("model parses")
    }

    fn context(kind: &str) -> ClassifierContext {
        let text = match kind {
            "choice" => {
                r#"{"state":{},"questions":{"s":{"type":"choice",
                "instructions":"i","criteria":{"good":"n","bad":"a"}}}}"#
            }
            "score2" => {
                r#"{"state":{},"questions":{"q":{"type":"score",
                "instructions":"i","criteria":["a","b"]}}}"#
            }
            "bool" => {
                r#"{"state":{},"questions":{"s":{"type":"bool",
                "instructions":"i","criteria":{"true":"t","false":"f"}}}}"#
            }
            _ => unreachable!("a known context"),
        };
        serde_json::from_str(text).expect("context parses")
    }

    #[test]
    fn the_url_drops_trailing_slashes_and_appends_decision() {
        assert_eq!(
            request_url("https://gw.example/v1/"),
            "https://gw.example/v1/decision"
        );
        assert_eq!(
            request_url("https://gw.example/v1///"),
            "https://gw.example/v1/decision"
        );
        assert_eq!(
            request_url("https://gw.example/v1"),
            "https://gw.example/v1/decision"
        );
    }

    #[test]
    fn the_body_is_the_measured_member_order() {
        let body = request_body(&model(), &context("choice"), Some("s9"));
        let names: Vec<&str> = body.keys().collect();
        assert_eq!(names, vec!["model", "context", "options"]);
        let sent = body
            .get("context")
            .and_then(JsonValue::as_object)
            .expect("context");
        let context_names: Vec<&str> = sent.keys().collect();
        assert_eq!(context_names, vec!["state", "questions"], "no images given");
        let options = body
            .get("options")
            .and_then(JsonValue::as_object)
            .expect("options");
        assert_eq!(
            options.get("sessionId").and_then(JsonValue::as_str),
            Some("s9")
        );
    }

    #[test]
    fn an_absent_session_omits_the_options_member() {
        let body = request_body(&model(), &context("choice"), None);
        assert!(body.get("options").is_none(), "absent, not null");
    }

    #[test]
    fn an_unknown_choice_is_refused_by_name() {
        let error = parse_answer(
            "s",
            &ClassifierQuestion::Choice(ClassifierChoiceQuestion {
                instructions: "i".to_string(),
                criteria: {
                    let mut criteria = OrderedMap::new();
                    criteria.insert("good".to_string(), "n".to_string());
                    criteria
                },
                extra: Default::default(),
            }),
            &JsonValue::parse(
                r#"{"type":"choice","choice":"nope","probabilities":{"good":0.5},"confidence":0.5}"#,
            )
            .expect("parses"),
        )
        .expect_err("refuses");
        assert_eq!(error, "dpi Decision returned unknown choice \"nope\" for s");
    }

    #[test]
    fn a_score_above_the_criteria_count_minus_one_is_refused() {
        // Two criteria allow 0 or 1, so 3 is out of range: measured, the message carries the value.
        let error = parse_answers(
            Some(
                &JsonValue::parse(r#"{"q":{"type":"score","score":3,"confidence":0.5}}"#)
                    .expect("parses"),
            ),
            &context("score2"),
        )
        .expect_err("refuses");
        assert_eq!(error, "dpi Decision returned out-of-range score for q: 3");
    }

    #[test]
    fn a_score_equal_to_maximum_is_accepted() {
        let parsed = parse_answers(
            Some(
                &JsonValue::parse(r#"{"q":{"type":"score","score":1,"confidence":0.5}}"#)
                    .expect("parses"),
            ),
            &context("score2"),
        )
        .expect("accepts");
        let Some(ClassifierAnswer::Score(answer)) = parsed.get("q") else {
            panic!("a score answer");
        };
        assert_eq!(answer.score.get(), 1.0);
    }

    #[test]
    fn a_probability_above_one_is_refused_with_its_path() {
        let error = parse_answers(
            Some(
                &JsonValue::parse(
                    r#"{"s":{"type":"choice","choice":"good",
                        "probabilities":{"good":1.5},"confidence":0.5}}"#,
                )
                .expect("parses"),
            ),
            &context("choice"),
        )
        .expect_err("refuses");
        assert_eq!(
            error,
            "dpi Decision returned out-of-range probability for s.good: 1.5"
        );
    }

    #[test]
    fn a_missing_answer_is_refused() {
        let error = parse_answers(
            Some(&JsonValue::parse("{}").expect("parses")),
            &context("bool"),
        )
        .expect_err("refuses");
        assert_eq!(error, "dpi Decision did not return an answer for s");
    }

    #[test]
    fn a_wrong_answer_tag_is_refused() {
        let error = parse_answers(
            Some(&JsonValue::parse(r#"{"s":{"type":"choice","choice":"x"}}"#).expect("parses")),
            &context("bool"),
        )
        .expect_err("refuses");
        assert_eq!(error, "dpi Decision did not return a bool answer for s");
    }

    #[test]
    fn images_need_a_model_that_accepts_them() {
        let mut text_only = model();
        text_only.input = vec![ModelInputModality::Text];
        let with_images: ClassifierContext = serde_json::from_str(
            r#"{"state":{},"images":[{"type":"image","data":"x","mimeType":"image/png"}],
                "questions":{}}"#,
        )
        .expect("parses");
        let error = check_request(&text_only, &with_images).expect_err("refuses");
        assert_eq!(
            error,
            "dpi Decision model cls-1 does not support image input"
        );
        check_request(&model(), &with_images).expect("accepts");
    }

    #[test]
    fn a_foreign_api_is_refused() {
        let mut foreign = model();
        foreign.api = dpi_ai_core::ClassifierApi::from("other");
        let error = check_request(&foreign, &context("choice")).expect_err("refuses");
        assert_eq!(error, "Unsupported classifier API: other");
    }

    #[test]
    fn usage_falls_back_to_the_sum_when_total_tokens_is_absent() {
        let usage = parse_usage(Some(
            &JsonValue::parse(r#"{"input":10,"output":5,"cacheRead":2,"cacheWrite":3}"#)
                .expect("parses"),
        ))
        .expect("a usage");
        assert_eq!(usage.total_tokens.get(), 20.0);
    }

    #[test]
    fn reported_counts_but_no_prices_leave_the_catalog_cost_to_the_caller() {
        let usage = parse_usage(Some(
            &JsonValue::parse(r#"{"input":10,"output":5}"#).expect("parses"),
        ))
        .expect("a usage");
        assert_eq!(usage.total_tokens.get(), 15.0);
        assert_eq!(usage.cost.total.get(), 0.0, "no service bill");
    }

    #[test]
    fn a_service_bill_wins_over_the_catalog() {
        let usage = parse_usage(Some(
            &JsonValue::parse(
                r#"{"input":1,"output":1,"cost":{"input":0.5,"output":0.25,
                    "cacheRead":0,"cacheWrite":0,"total":0.75,"totalFromProvider":true}}"#,
            )
            .expect("parses"),
        ))
        .expect("a usage");
        assert_eq!(usage.cost.total.get(), 0.75);
        assert_eq!(usage.cost.total_from_provider, Some(true));
    }

    #[test]
    fn a_body_without_usage_reports_none_but_still_answers() {
        let parsed = parse_response(
            &JsonValue::parse(r#"{"answers":{"s":{"type":"bool","probability":0.3}}}"#)
                .expect("parses"),
            &context("bool"),
        )
        .expect("parses");
        assert!(parsed.usage.is_none());
        assert!(parsed.response_id.is_none());
    }

    #[test]
    fn an_empty_response_id_is_dropped() {
        let parsed = parse_response(
            &JsonValue::parse(
                r#"{"answers":{"s":{"type":"bool","probability":0.3}},"responseId":""}"#,
            )
            .expect("parses"),
            &context("bool"),
        )
        .expect("parses");
        assert!(parsed.response_id.is_none(), "an empty id is not an id");
    }
}
