// The OpenAI Decisions adapter: `api/openai-decisions.ts`.
//
// `POST <baseUrl>/decisions` with `{model, input, questions}`. It shares `classifier-shared.ts` with
// `pi-decision`, so the transport is the same code; what differs is the envelope, and it differs in
// four ways that each needed measuring:
//
//   1. **`input` is a JSON string**, not an object: `JSON.stringify(context.state)`. With images it
//      becomes one `user` message holding the state as `input_text` and each image as an
//      `input_image` data URL.
//   2. **`questions` is an array**, not a map keyed by id, and each entry carries its `name`.
//   3. **`bool` becomes `predicate`**, and because a predicate has no criteria field the meanings of
//      true and false are appended to its instructions as `\n\nTrue means: …\nFalse means: …`. A
//      side whose meaning is empty is dropped, and a question with no meanings keeps its
//      instructions untouched.
//   4. **A `choice` criterion with an empty description** emits `{value}` with no `description`
//      member at all, rather than an empty string.
//
// Measured body, for the model and questions below:
//
//     {"model":"gpt-5","input":"{\"text\":\"hello\",\"n\":3}","questions":[
//       {"type":"choice","name":"sentiment","instructions":"pick",
//        "choices":[{"value":"good","description":"nice"},{"value":"bad"}]},
//       {"type":"score","name":"quality","instructions":"grade",
//        "levels":[{"label":"low"},{"label":"mid"},{"label":"high"}]},
//       {"type":"predicate","name":"spam",
//        "instructions":"is spam\n\nTrue means: spam\nFalse means: ham"}]}
//
// Usage is the shared `parseClassifierUsage`: `input_tokens_details.cached_tokens` is split out of
// `input`, `totalTokens` is the reported total input plus output, and the cost is the catalog price.
//
// A 504 is not retried and carries its own message, because Cloudflare answers 504 with an HTML page
// when a request runs past about five seconds, and retrying the same large input hits it again.

use dpi_ai_core::ClassifierImage;
use dpi_ai_core::json::{JsonObject, JsonValue, OrderedMap};
use dpi_ai_core::{
    ClassifierAnswer, ClassifierBoolAnswer, ClassifierChoiceAnswer, ClassifierContext,
    ClassifierModel, ClassifierQuestion, ClassifierResult, ClassifierScoreAnswer,
    ClassifierStopReason, DpiDecisionOptions, JsNumber, Usage, UsageCost,
};

use crate::dpi_decision::{self, ClassifierRequest, DecisionError};

/// The label every message carries.
const LABEL: &str = "OpenAI Decisions";

/// `openai-decisions`.
const API: &str = "openai-decisions";

/// The endpoint accepts at most this many image parts per request.
pub const MAX_IMAGES: usize = 128;

/// `NO_RETRY_STATUSES`: a gateway timeout is not retried, because the same input times out again.
pub const NO_RETRY_STATUSES: &[u16] = &[504];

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

/// `predicateInstructions`: the true/false meanings appended to the instructions.
///
/// A side with an empty meaning is dropped, and with both empty the instructions come back
/// unchanged rather than gaining an empty paragraph.
fn predicate_instructions(question: &dpi_ai_core::ClassifierBoolQuestion) -> String {
    let mut meanings = Vec::new();
    if !question.criteria.true_label.is_empty() {
        meanings.push(format!("True means: {}", question.criteria.true_label));
    }
    if !question.criteria.false_label.is_empty() {
        meanings.push(format!("False means: {}", question.criteria.false_label));
    }
    if meanings.is_empty() {
        question.instructions.clone()
    } else {
        format!("{}\n\n{}", question.instructions, meanings.join("\n"))
    }
}

/// `wireQuestion`: one question in the Decisions shape, in the original's member order.
fn wire_question(name: &str, question: &ClassifierQuestion) -> JsonValue {
    let mut object = JsonObject::new();
    match question {
        ClassifierQuestion::Choice(asked) => {
            object.insert("type", JsonValue::from("choice"));
            object.insert("name", JsonValue::from(name.to_string()));
            object.insert("instructions", JsonValue::from(asked.instructions.clone()));
            let choices: Vec<JsonValue> = asked
                .criteria
                .iter()
                .map(|(value, description)| {
                    let mut choice = JsonObject::new();
                    choice.insert("value", JsonValue::from(value.to_string()));
                    // An empty description omits the member rather than sending `""`.
                    if !description.is_empty() {
                        choice.insert("description", JsonValue::from(description.to_string()));
                    }
                    JsonValue::Object(choice)
                })
                .collect();
            object.insert("choices", JsonValue::Array(choices));
        }
        ClassifierQuestion::Score(asked) => {
            object.insert("type", JsonValue::from("score"));
            object.insert("name", JsonValue::from(name.to_string()));
            object.insert("instructions", JsonValue::from(asked.instructions.clone()));
            let levels: Vec<JsonValue> = asked
                .criteria
                .iter()
                .map(|label| {
                    let mut level = JsonObject::new();
                    level.insert("label", JsonValue::from(label.clone()));
                    JsonValue::Object(level)
                })
                .collect();
            object.insert("levels", JsonValue::Array(levels));
        }
        ClassifierQuestion::Bool(asked) => {
            object.insert("type", JsonValue::from("predicate"));
            object.insert("name", JsonValue::from(name.to_string()));
            object.insert(
                "instructions",
                JsonValue::from(predicate_instructions(asked)),
            );
        }
    }
    JsonValue::Object(object)
}

/// `wireInput`: the state as JSON text, or one `user` message when images are present.
fn wire_input(context: &ClassifierContext) -> Result<JsonValue, DecisionError> {
    let state = JsonValue::Object(context.state.clone()).to_json_text();
    let images: &[ClassifierImage] = context.images.as_deref().unwrap_or_default();
    if images.is_empty() {
        return Ok(JsonValue::from(state));
    }
    if images.len() > MAX_IMAGES {
        return Err(format!(
            "{LABEL} accepts at most {MAX_IMAGES} images, got {}",
            images.len()
        ));
    }
    let mut content = Vec::with_capacity(images.len() + 1);
    let mut text = JsonObject::new();
    text.insert("type", JsonValue::from("input_text"));
    text.insert("text", JsonValue::from(state));
    content.push(JsonValue::Object(text));
    for image in images {
        let mut part = JsonObject::new();
        part.insert("type", JsonValue::from("input_image"));
        part.insert(
            "image_url",
            JsonValue::from(format!("data:{};base64,{}", image.media_type, image.data)),
        );
        content.push(JsonValue::Object(part));
    }
    let mut message = JsonObject::new();
    message.insert("role", JsonValue::from("user"));
    message.insert("content", JsonValue::Array(content));
    Ok(JsonValue::Array(vec![JsonValue::Object(message)]))
}

/// The request body, in the original's member order.
pub fn request_body(
    model: &ClassifierModel,
    context: &ClassifierContext,
) -> Result<JsonObject, DecisionError> {
    let questions: Vec<JsonValue> = context
        .questions
        .iter()
        .map(|(id, question)| wire_question(id, question))
        .collect();
    let mut body = JsonObject::new();
    body.insert("model", JsonValue::from(model.id.clone()));
    body.insert("input", wire_input(context)?);
    body.insert("questions", JsonValue::Array(questions));
    Ok(body)
}

/// `choiceProbabilities`: the `[{value, probability}]` array as a map.
fn choice_probabilities(
    value: Option<&JsonValue>,
    id: &str,
) -> Result<OrderedMap<JsNumber>, DecisionError> {
    let Some(entries) = value.and_then(JsonValue::as_array) else {
        return Err(format!("{LABEL} returned invalid probabilities for {id}"));
    };
    let mut probabilities = OrderedMap::new();
    for entry in entries {
        let Some(object) = entry.as_object() else {
            return Err(format!("{LABEL} returned invalid probabilities for {id}"));
        };
        let Some(name) = object.get("value").and_then(JsonValue::as_str) else {
            return Err(format!("{LABEL} returned invalid probabilities for {id}"));
        };
        let probability = required_number(
            object.get("probability"),
            &format!("probability for {id}.{name}"),
        )?;
        probabilities.insert(name.to_string(), JsNumber::new(probability));
    }
    Ok(probabilities)
}

/// `parseAnswer`: one answer, checked against the question it answers.
fn parse_answer(
    id: &str,
    question: &ClassifierQuestion,
    answer: &JsonObject,
) -> Result<ClassifierAnswer, DecisionError> {
    let tag = answer
        .get("type")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    if tag == "refusal" {
        return Err(format!("{LABEL} refused to answer {id}"));
    }
    match question {
        ClassifierQuestion::Choice(_) => {
            let choice = if tag == "choice" {
                answer.get("choice").and_then(JsonValue::as_str)
            } else {
                None
            };
            let Some(choice) = choice else {
                return Err(format!("{LABEL} did not return a choice answer for {id}"));
            };
            // Unlike pi-decision, the choice is not checked against the criteria here: measured,
            // this adapter passes it through and only the probabilities are validated.
            Ok(ClassifierAnswer::Choice(ClassifierChoiceAnswer {
                choice: choice.to_string(),
                probabilities: choice_probabilities(answer.get("probabilities"), id)?,
                confidence: JsNumber::new(required_number(
                    answer.get("confidence"),
                    &format!("confidence for {id}"),
                )?),
                extra: Default::default(),
            }))
        }
        ClassifierQuestion::Score(_) => {
            if tag != "score" {
                return Err(format!("{LABEL} did not return a score answer for {id}"));
            }
            Ok(ClassifierAnswer::Score(ClassifierScoreAnswer {
                score: JsNumber::new(required_number(
                    answer.get("score"),
                    &format!("score for {id}"),
                )?),
                confidence: JsNumber::new(required_number(
                    answer.get("confidence"),
                    &format!("confidence for {id}"),
                )?),
                extra: Default::default(),
            }))
        }
        ClassifierQuestion::Bool(_) => {
            if tag != "predicate" {
                return Err(format!(
                    "{LABEL} did not return a predicate answer for {id}"
                ));
            }
            Ok(ClassifierAnswer::Bool(ClassifierBoolAnswer {
                probability: JsNumber::new(required_number(
                    answer.get("probability"),
                    &format!("probability for {id}"),
                )?),
                extra: Default::default(),
            }))
        }
    }
}

/// `parseAnswers`: the array indexed by `name`, refused when a question has no answer.
fn parse_answers(
    value: Option<&JsonValue>,
    context: &ClassifierContext,
) -> Result<OrderedMap<ClassifierAnswer>, DecisionError> {
    let Some(entries) = value.and_then(JsonValue::as_array) else {
        return Err(format!("{LABEL} returned an unexpected response"));
    };
    // Later entries win, as the original's `Map.set` does.
    let mut by_name: Vec<(&str, &JsonObject)> = Vec::new();
    for entry in entries {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let Some(name) = object.get("name").and_then(JsonValue::as_str) else {
            continue;
        };
        if let Some(existing) = by_name.iter_mut().find(|(known, _)| *known == name) {
            existing.1 = object;
        } else {
            by_name.push((name, object));
        }
    }
    let mut answers = OrderedMap::new();
    for (id, question) in context.questions.iter() {
        let Some((_, answer)) = by_name.iter().find(|(name, _)| *name == id) else {
            return Err(format!("{LABEL} did not return an answer for {id}"));
        };
        answers.insert(id, parse_answer(id, question, answer)?);
    }
    Ok(answers)
}

/// `tokenCount`: a positive finite number, else zero.
fn token_count(value: Option<&JsonValue>) -> f64 {
    match value.and_then(as_f64) {
        Some(number) if number.is_finite() && number > 0.0 => number,
        _ => 0.0,
    }
}

/// `parseClassifierUsage`: the shared usage rule.
///
/// `cached_tokens` and `cache_write_tokens` are included in `input_tokens`, so they are split out of
/// `input`; `totalTokens` is the reported total input plus output, which is why it is not simply
/// `input + output` after the split.
pub fn parse_usage(value: Option<&JsonValue>) -> Option<Usage> {
    let object = value.and_then(JsonValue::as_object)?;
    if object.get("input_tokens").is_none() && object.get("output_tokens").is_none() {
        return None;
    }
    let total_input = token_count(object.get("input_tokens"));
    let output = token_count(object.get("output_tokens"));
    let details = object
        .get("input_tokens_details")
        .and_then(JsonValue::as_object);
    let cache_read =
        token_count(details.and_then(|details| details.get("cached_tokens"))).min(total_input);
    let cache_write = token_count(details.and_then(|details| details.get("cache_write_tokens")))
        .min(total_input - cache_read);
    Some(Usage {
        input: JsNumber::new(total_input - cache_read - cache_write),
        output: JsNumber::new(output),
        cache_read: JsNumber::new(cache_read),
        cache_write: JsNumber::new(cache_write),
        cache_write1h: None,
        reasoning: None,
        total_tokens: JsNumber::new(total_input + output),
        cost: UsageCost::default(),
        extra: Default::default(),
    })
}

/// The result a failed call produces.
fn failure(model: &ClassifierModel, aborted: bool, message: String) -> ClassifierResult {
    ClassifierResult {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        answers: OrderedMap::new(),
        usage: None,
        response_id: None,
        stop_reason: if aborted {
            ClassifierStopReason::Aborted
        } else {
            ClassifierStopReason::Error
        },
        error_message: Some(message),
        timestamp: JsNumber::new(0.0),
        extra: Default::default(),
    }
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

/// `classify`: validate, send, parse, as one result.
pub async fn classify(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: Option<&DpiDecisionOptions>,
    request: &ClassifierRequest,
) -> ClassifierResult {
    let aborted = request
        .hooks
        .cancel
        .as_ref()
        .is_some_and(dpi_ai_core::CancelToken::is_cancelled);
    let fail = |message: String| {
        let mut result = failure(model, aborted, message);
        result.timestamp = JsNumber::new(request.timestamp);
        result
    };

    if model.api.as_str() != API {
        return fail(format!(
            "Unsupported classifier API: {}",
            model.api.as_str()
        ));
    }
    let body = match request_body(model, context) {
        Ok(body) => body,
        Err(message) => return fail(message),
    };
    let mut payload = body;
    if let Some(inspect) = &request.hooks.on_payload
        && let Some(replacement) = inspect(&payload)
    {
        payload = replacement;
    }
    // This adapter's path is `/decisions`, where `pi-decision`'s is `/decision`: measured, and the
    // end-to-end test caught the port reusing the wrong one.
    let url = format!("{}/decisions", model.base_url.trim_end_matches('/'));
    let decoded = match dpi_decision::post_classifier_request_at(
        model,
        context,
        options,
        &payload,
        request,
        NO_RETRY_STATUSES,
        &url,
    )
    .await
    {
        Ok(decoded) => decoded,
        Err(error) => return fail(error_message_for(&error)),
    };
    // Measured: the usage is read before the answers, because a request with malformed or refused
    // answers was still billed.
    let usage = parse_usage(decoded.get("usage"));
    let answers = match parse_answers(decoded.get("answers"), context) {
        Ok(answers) => answers,
        Err(message) => return fail(message),
    };
    ClassifierResult {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        answers,
        usage,
        response_id: None,
        stop_reason: ClassifierStopReason::Stop,
        error_message: None,
        timestamp: JsNumber::new(request.timestamp),
        extra: Default::default(),
    }
}

/// `errorMessage` for a transport failure: the gateway line, or the shared composition.
#[must_use]
pub fn error_message_for(error: &crate::http::HttpError) -> String {
    if error.status() == Some(504) {
        return format!(
            "{LABEL} error (504): the request timed out at the gateway. Very large inputs \
             (above roughly 600K tokens) currently exceed its time limit."
        );
    }
    crate::error_body::format_provider_error(
        &crate::error_body::normalize_provider_error(error),
        Some(&format!("{LABEL} error")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> ClassifierModel {
        let text = r#"{"type":"classifier","id":"gpt-5","name":"G","api":"openai-decisions",
            "provider":"openai","baseUrl":"https://api.openai.com/v1/","input":["text","image"],
            "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0.2},
            "contextWindow":8000}"#;
        serde_json::from_str(text).expect("model parses")
    }

    fn context() -> ClassifierContext {
        serde_json::from_str(
            r#"{"state":{"text":"hello","n":3},"questions":{
                "sentiment":{"type":"choice","instructions":"pick",
                    "criteria":{"good":"nice","bad":""}},
                "quality":{"type":"score","instructions":"grade","criteria":["low","mid","high"]},
                "spam":{"type":"bool","instructions":"is spam",
                    "criteria":{"true":"spam","false":"ham"}},
                "empty":{"type":"bool","instructions":"no meanings",
                    "criteria":{"true":"","false":""}}}}"#,
        )
        .expect("context parses")
    }

    #[test]
    fn the_body_is_the_recorded_one() {
        let body = request_body(&model(), &context()).expect("builds");
        assert_eq!(
            JsonValue::Object(body).to_json_text(),
            concat!(
                r#"{"model":"gpt-5","input":"{\"text\":\"hello\",\"n\":3}","questions":["#,
                r#"{"type":"choice","name":"sentiment","instructions":"pick","#,
                r#""choices":[{"value":"good","description":"nice"},{"value":"bad"}]},"#,
                r#"{"type":"score","name":"quality","instructions":"grade","#,
                r#""levels":[{"label":"low"},{"label":"mid"},{"label":"high"}]},"#,
                r#"{"type":"predicate","name":"spam","#,
                r#""instructions":"is spam\n\nTrue means: spam\nFalse means: ham"},"#,
                r#"{"type":"predicate","name":"empty","instructions":"no meanings"}]}"#
            )
        );
    }

    #[test]
    fn a_state_without_images_is_a_json_string_not_an_object() {
        let body = request_body(&model(), &context()).expect("builds");
        assert!(
            body.get("input").and_then(JsonValue::as_str).is_some(),
            "the state is sent as text"
        );
    }

    #[test]
    fn images_become_one_user_message_with_data_urls() {
        let context: ClassifierContext = serde_json::from_str(
            r#"{"state":{"a":1},"images":[{"type":"image","data":"QUJD","mimeType":"image/png"}],
                "questions":{}}"#,
        )
        .expect("parses");
        let body = request_body(&model(), &context).expect("builds");
        assert_eq!(
            body.get("input")
                .map(JsonValue::to_json_text)
                .unwrap_or_default(),
            concat!(
                r#"[{"role":"user","content":[{"type":"input_text","text":"{\"a\":1}"},"#,
                r#"{"type":"input_image","image_url":"data:image/png;base64,QUJD"}]}]"#
            )
        );
    }

    #[test]
    fn more_than_the_limit_of_images_is_refused_with_the_count() {
        let images: Vec<ClassifierImage> = (0..129)
            .map(|_| ClassifierImage {
                block_type: "image".to_string(),
                data: "x".to_string(),
                media_type: "image/png".to_string(),
                extra: Default::default(),
            })
            .collect();
        let context = ClassifierContext {
            state: JsonObject::new(),
            images: Some(images),
            questions: OrderedMap::new(),
            extra: Default::default(),
        };
        let error = request_body(&model(), &context).expect_err("refuses");
        assert_eq!(
            error,
            "OpenAI Decisions accepts at most 128 images, got 129"
        );
    }

    #[test]
    fn a_refusal_is_reported_as_a_refusal() {
        let error = parse_answers(Some(&JsonValue::parse("[]").expect("parses")), &context())
            .expect_err("refuses");
        assert_eq!(
            error,
            "OpenAI Decisions did not return an answer for sentiment"
        );
    }

    #[test]
    fn a_refusal_tag_names_the_question() {
        let single: ClassifierContext = serde_json::from_str(
            r#"{"state":{},"questions":{"s":{"type":"bool","instructions":"i",
                "criteria":{"true":"t","false":"f"}}}}"#,
        )
        .expect("parses");
        let error = parse_answers(
            Some(&JsonValue::parse(r#"[{"type":"refusal","name":"s"}]"#).expect("parses")),
            &single,
        )
        .expect_err("refuses");
        assert_eq!(error, "OpenAI Decisions refused to answer s");
    }

    #[test]
    fn probabilities_are_read_from_the_array_shape() {
        let single: ClassifierContext = serde_json::from_str(
            r#"{"state":{},"questions":{"s":{"type":"choice","instructions":"i",
                "criteria":{"good":"n"}}}}"#,
        )
        .expect("parses");
        let answers = parse_answers(
            Some(
                &JsonValue::parse(
                    r#"[{"type":"choice","name":"s","choice":"good",
                        "probabilities":[{"value":"good","probability":0.9}],"confidence":0.9}]"#,
                )
                .expect("parses"),
            ),
            &single,
        )
        .expect("accepts");
        let Some(ClassifierAnswer::Choice(answer)) = answers.get("s") else {
            panic!("a choice answer");
        };
        assert_eq!(
            answer.probabilities.get("good").map(|value| value.get()),
            Some(0.9)
        );
    }

    #[test]
    fn an_invalid_probability_names_its_path() {
        let single: ClassifierContext = serde_json::from_str(
            r#"{"state":{},"questions":{"s":{"type":"choice","instructions":"i",
                "criteria":{"good":"n"}}}}"#,
        )
        .expect("parses");
        let error = parse_answers(
            Some(
                &JsonValue::parse(
                    r#"[{"type":"choice","name":"s","choice":"good",
                        "probabilities":[{"value":"good","probability":"x"}],"confidence":0.9}]"#,
                )
                .expect("parses"),
            ),
            &single,
        )
        .expect_err("refuses");
        assert_eq!(
            error,
            "OpenAI Decisions returned an invalid probability for s.good"
        );
    }

    #[test]
    fn a_wrong_answer_tag_names_what_was_expected() {
        let single: ClassifierContext = serde_json::from_str(
            r#"{"state":{},"questions":{"s":{"type":"bool","instructions":"i",
                "criteria":{"true":"t","false":"f"}}}}"#,
        )
        .expect("parses");
        let error = parse_answers(
            Some(
                &JsonValue::parse(r#"[{"type":"predicate2","name":"s","probability":0.1}]"#)
                    .expect("parses"),
            ),
            &single,
        )
        .expect_err("refuses");
        assert_eq!(
            error,
            "OpenAI Decisions did not return a predicate answer for s"
        );
    }

    /// Measured: unlike `pi-decision`, this adapter does not check the chosen value against the
    /// criteria. A choice outside them passes through, and the probabilities are still validated.
    #[test]
    fn a_choice_outside_the_criteria_is_passed_through() {
        let single: ClassifierContext = serde_json::from_str(
            r#"{"state":{},"questions":{"s":{"type":"choice","instructions":"i",
                "criteria":{"good":"n"}}}}"#,
        )
        .expect("parses");
        let answers = parse_answers(
            Some(
                &JsonValue::parse(
                    r#"[{"type":"choice","name":"s","choice":"NOT_A_CRITERION",
                        "probabilities":[{"value":"good","probability":0.5}],"confidence":0.5}]"#,
                )
                .expect("parses"),
            ),
            &single,
        )
        .expect("accepts");
        let Some(ClassifierAnswer::Choice(answer)) = answers.get("s") else {
            panic!("a choice answer");
        };
        assert_eq!(answer.choice, "NOT_A_CRITERION");
    }

    /// Measured: two answers sharing a name resolve to the later one, as the original's `Map.set`
    /// does.
    #[test]
    fn a_duplicate_answer_name_takes_the_later_one() {
        let single: ClassifierContext = serde_json::from_str(
            r#"{"state":{},"questions":{"s":{"type":"choice","instructions":"i",
                "criteria":{"good":"n"}}}}"#,
        )
        .expect("parses");
        let answers = parse_answers(
            Some(
                &JsonValue::parse(
                    r#"[{"type":"choice","name":"s","choice":"first",
                        "probabilities":[],"confidence":0.1},
                       {"type":"choice","name":"s","choice":"second",
                        "probabilities":[],"confidence":0.9}]"#,
                )
                .expect("parses"),
            ),
            &single,
        )
        .expect("accepts");
        let Some(ClassifierAnswer::Choice(answer)) = answers.get("s") else {
            panic!("a choice answer");
        };
        assert_eq!(answer.choice, "second");
    }

    #[test]
    fn answers_that_are_not_an_array_are_refused() {
        let error = parse_answers(Some(&JsonValue::parse("{}").expect("parses")), &context())
            .expect_err("refuses");
        assert_eq!(error, "OpenAI Decisions returned an unexpected response");
    }

    #[test]
    fn usage_splits_cached_tokens_out_of_the_input() {
        // Measured: 100 input with 40 cached becomes input 60, cacheRead 40, totalTokens 120 -
        // the total is the *unsplit* input plus the output.
        let usage = parse_usage(Some(
            &JsonValue::parse(
                r#"{"input_tokens":100,"output_tokens":20,
                    "input_tokens_details":{"cached_tokens":40}}"#,
            )
            .expect("parses"),
        ))
        .expect("a usage");
        assert_eq!(usage.input.get(), 60.0);
        assert_eq!(usage.cache_read.get(), 40.0);
        assert_eq!(usage.output.get(), 20.0);
        assert_eq!(usage.total_tokens.get(), 120.0);
    }

    #[test]
    fn a_usage_without_either_count_is_absent() {
        assert!(
            parse_usage(Some(&JsonValue::parse(r#"{"nope":1}"#).expect("parses"))).is_none(),
            "no counts means no usage object"
        );
        assert!(parse_usage(None).is_none());
    }

    #[test]
    fn a_gateway_timeout_has_its_own_message() {
        let error = crate::http::HttpError::Status {
            status: 504,
            status_text: "Gateway Timeout".to_string(),
            headers: crate::headers::Headers::new(),
            body: "<html>".to_string(),
        };
        assert_eq!(
            error_message_for(&error),
            "OpenAI Decisions error (504): the request timed out at the gateway. Very large \
             inputs (above roughly 600K tokens) currently exceed its time limit."
        );
    }

    #[test]
    fn another_status_uses_the_shared_composition() {
        let error = crate::http::HttpError::Status {
            status: 400,
            status_text: "Bad Request".to_string(),
            headers: crate::headers::Headers::new(),
            body: r#"{"error":{"message":"bad"}}"#.to_string(),
        };
        assert_eq!(
            error_message_for(&error),
            r#"OpenAI Decisions error (400): {"error":{"message":"bad"}}"#
        );
    }
}
