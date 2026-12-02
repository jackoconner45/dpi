// The System One shared transport: `api/system-one-shared.ts`.
//
// TypeSafe's System One protocol, served by several services that differ only in their envelope. The
// portable half is the wire request: how images are attached and how a public `bool` question
// becomes a wire-level `noul`. Both are measured from the original, driving the real
// `classifySystemOne` through a scripted transport.
//
// Three image shapes, chosen by `compat.imageInput` (the model's setting winning over the
// transport's default):
//
//   `assets`            `assets: {"<image-1>": {type:"image", format:"png", data_base64:…}}` and
//                       `state: ["<image-1>", … , state]`. PNG and JPEG only, because those are the
//                       only two formats System One assets define.
//   `images`            `images: ["data:image/png;base64,…"]`, at most four. PNG, JPEG and WebP.
//   `state-image-urls`  `state: [{type:"image_url", image_url:{url}}, … , state]`. Any media type,
//                       because the serving model validates it.
//
// Measured bodies, for a state `{"text":"hi"}` and one PNG:
//
//   assets            {"state":["<image-1>",{"text":"hi"}], …, "assets":{"<image-1>":{…}}}
//   images            {"state":{"text":"hi"}, …, "images":["data:image/png;base64,QUJD"]}
//   state-image-urls  {"state":[{"type":"image_url","image_url":{"url":"data:…"}},{"text":"hi"}], …}
//
// Note where the images go: `assets` and `state-image-urls` **prepend to the state**, wrapping it in
// an array, while `images` is a sibling field and leaves the state alone. And the asset names must be
// referenced from the state, which is why the names are prepended rather than the assets alone being
// attached.
//
// A `bool` question is sent as `{...question, type:"noul"}` - the criteria are kept, only the tag
// changes - and the answer comes back as `{type:"noul", noul: <probability>}`, which maps back to the
// public `{type:"bool", probability}`.

use dpi_ai_core::json::{JsonObject, JsonValue, OrderedMap};
use dpi_ai_core::{
    ClassifierAnswer, ClassifierApi, ClassifierBoolAnswer, ClassifierChoiceAnswer,
    ClassifierContext, ClassifierImage, ClassifierModel, ClassifierQuestion, ClassifierResult,
    ClassifierScoreAnswer, ClassifierStopReason, DpiDecisionOptions, JsNumber,
};

use crate::classifier_shared::{ClassifierCall, parse_classifier_usage, post_classifier_request};
use crate::error_body::{format_provider_error, normalize_provider_error};
use crate::openrouter_cost::{
    ReportedCost, UpstreamDetails, apply_reported_cost, is_openrouter_model,
};

/// A refusal from the pure half: a message the caller prefixes with its transport's label.
pub type SystemOneError = String;

/// The media types a System One asset can carry, and the `format` it maps to.
const ASSET_FORMATS: &[(&str, &str)] = &[("image/png", "png"), ("image/jpeg", "jpeg")];

/// The media types a Clef `images` list accepts.
const DATA_URL_TYPES: &[&str] = &["image/png", "image/jpeg", "image/webp"];

/// Clef accepts at most this many images per request.
pub const MAX_DATA_URL_IMAGES: usize = 4;

/// `imageInput`: how a service takes images.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageInput {
    /// TypeSafe's `assets` map with names referenced from the state.
    Assets,
    /// Clef's `images` list of data URLs.
    Images,
    /// OpenRouter's data-URL parts placed before the state.
    StateImageUrls,
}

impl ImageInput {
    /// The mode a `compat.imageInput` string names, if it names one.
    #[must_use]
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "assets" => Some(Self::Assets),
            "images" => Some(Self::Images),
            "state-image-urls" => Some(Self::StateImageUrls),
            _ => None,
        }
    }
}

/// The System One request body before a transport wraps it.
pub struct WireRequest {
    /// The state, or with images a list of the images or their names followed by the state.
    pub state: JsonValue,
    /// The questions, keyed by id.
    pub questions: JsonObject,
    /// Images as assets, keyed by the names the state references.
    pub assets: Option<JsonObject>,
    /// Images as data URLs.
    pub images: Option<Vec<String>>,
}

/// `wireRequest`: the state and questions, with `bool` mapped to `noul`.
///
/// The criteria of a `noul` question are kept unchanged: only the tag differs, so a bridge that
/// rebuilt the object would risk dropping a field.
#[must_use]
pub fn wire_request(context: &ClassifierContext) -> WireRequest {
    let mut questions = JsonObject::new();
    for (id, question) in context.questions.iter() {
        questions.insert(id, question_to_wire(question));
    }
    WireRequest {
        state: JsonValue::Object(context.state.clone()),
        questions,
        assets: None,
        images: None,
    }
}

/// One question as the wire wants it, with `bool` carrying the `noul` tag.
fn question_to_wire(question: &ClassifierQuestion) -> JsonValue {
    let mut object = JsonObject::new();
    match question {
        ClassifierQuestion::Choice(asked) => {
            object.insert("type", JsonValue::from("choice"));
            object.insert("instructions", JsonValue::from(asked.instructions.clone()));
            // A criterion's description may be empty; the wire carries whatever the author wrote,
            // because System One's choice criteria are a plain string map rather than objects.
            object.insert("criteria", JsonValue::Object(asked.criteria_to_object()));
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
            object.insert("type", JsonValue::from("noul"));
            object.insert("instructions", JsonValue::from(asked.instructions.clone()));
            let mut criteria = JsonObject::new();
            criteria.insert("true", JsonValue::from(asked.criteria.true_label.clone()));
            criteria.insert("false", JsonValue::from(asked.criteria.false_label.clone()));
            object.insert("criteria", JsonValue::Object(criteria));
        }
    }
    JsonValue::Object(object)
}

/// `addImages`: attaches the images in `input`'s form, refusing a media type that form cannot take.
///
/// Returns the refusal, so the caller prefixes it with the transport label - which is why these
/// messages read `<label> accepts …` rather than naming a provider here.
pub fn add_images(
    model_id: &str,
    input: ImageInput,
    images: &[ClassifierImage],
    request: &mut WireRequest,
) -> Result<(), SystemOneError> {
    match input {
        ImageInput::Images => {
            if images.len() > MAX_DATA_URL_IMAGES {
                return Err(format!(
                    "accepts at most {MAX_DATA_URL_IMAGES} images for {model_id}, got {}",
                    images.len()
                ));
            }
            let mut urls = Vec::with_capacity(images.len());
            for image in images {
                if !DATA_URL_TYPES.contains(&image.media_type.as_str()) {
                    return Err(format!(
                        "accepts PNG, JPEG, and WebP images for {model_id}, got {}",
                        image.media_type
                    ));
                }
                urls.push(format!("data:{};base64,{}", image.media_type, image.data));
            }
            request.images = Some(urls);
            Ok(())
        }
        ImageInput::StateImageUrls => {
            // Any media type: the serving model validates the image, not this transport.
            let mut parts = Vec::with_capacity(images.len() + 1);
            for image in images {
                let mut inner = JsonObject::new();
                inner.insert(
                    "url",
                    JsonValue::from(format!("data:{};base64,{}", image.media_type, image.data)),
                );
                let mut part = JsonObject::new();
                part.insert("type", JsonValue::from("image_url"));
                part.insert("image_url", JsonValue::Object(inner));
                parts.push(JsonValue::Object(part));
            }
            parts.push(request.state.clone());
            request.state = JsonValue::Array(parts);
            Ok(())
        }
        ImageInput::Assets => {
            let mut assets = JsonObject::new();
            for (index, image) in images.iter().enumerate() {
                let Some((_, format)) = ASSET_FORMATS
                    .iter()
                    .find(|(media_type, _)| *media_type == image.media_type.as_str())
                else {
                    return Err(format!(
                        "accepts PNG and JPEG images for {model_id}, got {}",
                        image.media_type
                    ));
                };
                let mut asset = JsonObject::new();
                asset.insert("type", JsonValue::from("image"));
                asset.insert("format", JsonValue::from((*format).to_string()));
                asset.insert("data_base64", JsonValue::from(image.data.clone()));
                assets.insert(format!("<image-{}>", index + 1), JsonValue::Object(asset));
            }
            // Every asset must be referenced from the state, so the names go before it - which is
            // also where Clef places its images.
            let mut parts: Vec<JsonValue> = assets
                .keys()
                .map(|name| JsonValue::from(name.to_string()))
                .collect();
            parts.push(request.state.clone());
            request.state = JsonValue::Array(parts);
            request.assets = Some(assets);
            Ok(())
        }
    }
}

/// The body a transport posts: the state, questions and whichever image form was used.
#[must_use]
pub fn body_of(request: &WireRequest) -> JsonObject {
    let mut body = JsonObject::new();
    body.insert("state", request.state.clone());
    body.insert("questions", JsonValue::Object(request.questions.clone()));
    if let Some(images) = &request.images {
        body.insert(
            "images",
            JsonValue::Array(images.iter().cloned().map(JsonValue::from).collect()),
        );
    }
    if let Some(assets) = &request.assets {
        body.insert("assets", JsonValue::Object(assets.clone()));
    }
    body
}

/// The compatibility settings of one System One service, with both fields resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedSystemOneCompat {
    /// How the service takes the context's images.
    pub image_input: ImageInput,
    /// Whether the service needs its experimental image opt-in header.
    pub send_image_opt_in_header: bool,
}

/// The differences between the services that serve System One models.
///
/// Two transports call [`classify_system_one`] through this: `cloudflare-workers-ai-system-one` (the
/// Workers AI REST envelope, whose run record nests the output) and `typesafe-system-one` (the native
/// protocol, which OpenRouter also serves). Everything else about the call - the wire body, the image
/// forms, the answers - is shared.
pub trait SystemOneTransport: Send + Sync {
    /// The classifier api this transport implements.
    fn api(&self) -> &ClassifierApi;

    /// The service name the transport's messages carry.
    fn label(&self) -> &'static str;

    /// The compatibility settings a model that does not set them in `compat` gets.
    fn detect_compat(&self, model: &ClassifierModel) -> ResolvedSystemOneCompat;

    /// The absolute request URL.
    fn url(&self, model: &ClassifierModel) -> String;

    /// Wraps the System One request in the service's envelope.
    fn payload(&self, model: &ClassifierModel, request: &WireRequest) -> JsonObject;

    /// Extracts the System One output - `{answers, usage}`, and `id` when reported - from the
    /// service's response envelope.
    fn output(&self, body: &JsonValue) -> Result<JsonValue, SystemOneError>;
}

/// `classifySystemOne`: one System One classification over a transport.
///
/// Every failure except the two dispatch refusals ends as a `ClassifierResult` with `stopReason`
/// `error` (or `aborted`), because the original catches and reports rather than throwing. Those two
/// refusals - a model on the wrong api, and a model asked for images it does not accept - are reported
/// the same way, through the same catch, so nothing escapes.
///
/// `compat` is a `JsonObject` in this crate (`ProviderCompat` is the schema-defined superset), so the
/// two members this path reads are looked up by name rather than by type: `imageInput` and
/// `sendImageOptInHeader`. A member the model does not set falls back to what the transport detects.
pub async fn classify_system_one(
    transport: &dyn SystemOneTransport,
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: Option<&DpiDecisionOptions>,
    call: &ClassifierCall,
) -> ClassifierResult {
    let mut output = ClassifierResult {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        answers: OrderedMap::new(),
        usage: None,
        response_id: None,
        stop_reason: ClassifierStopReason::Stop,
        error_message: None,
        timestamp: JsNumber::new(call.timestamp),
        extra: Default::default(),
    };

    // Read before the answers are parsed: a request with malformed answers was still billed, so its
    // usage is reported with the error - which is why the response id and usage are assigned first.
    let answered = match run_system_one(transport, model, context, options, call).await {
        Ok(answered) => answered,
        Err(message) => return failed(output, call, message),
    };
    output.response_id = answered.response_id;
    output.usage = answered.usage;
    match parse_answers(answered.output.get("answers"), context) {
        Ok(answers) => output.answers = answers,
        Err(fragment) => return failed(output, call, format!("{} {fragment}", transport.label())),
    }
    output
}

/// The transport's own output, with the two members read off it before the answers are parsed.
struct SystemOneAnswer {
    output: JsonValue,
    usage: Option<dpi_ai_core::Usage>,
    response_id: Option<String>,
}

/// Marks a result as failed, keeping whatever was already read off the response.
fn failed(
    mut output: ClassifierResult,
    call: &ClassifierCall,
    message: String,
) -> ClassifierResult {
    output.stop_reason = if call
        .hooks
        .cancel
        .as_ref()
        .is_some_and(dpi_ai_core::CancelToken::is_cancelled)
    {
        ClassifierStopReason::Aborted
    } else {
        ClassifierStopReason::Error
    };
    output.error_message = Some(message);
    output
}

/// The call itself, with every failure already shaped into the message a caller reads.
async fn run_system_one(
    transport: &dyn SystemOneTransport,
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: Option<&DpiDecisionOptions>,
    call: &ClassifierCall,
) -> Result<SystemOneAnswer, String> {
    let label = transport.label();
    if model.api != *transport.api() {
        return Err(format!(
            "Unsupported classifier API: {}",
            model.api.as_str()
        ));
    }
    let mut request = wire_request(context);
    let mut call_options = options.cloned();
    if let Some(images) = context.images.as_ref().filter(|images| !images.is_empty()) {
        if !model
            .input
            .contains(&dpi_ai_core::ModelInputModality::Image)
        {
            return Err(format!(
                "{label} does not support image input for {}",
                model.id
            ));
        }
        let detected = transport.detect_compat(model);
        let declared = model
            .compat
            .as_ref()
            .and_then(|compat| compat.get("imageInput"))
            .and_then(JsonValue::as_str)
            .and_then(ImageInput::from_wire);
        add_images(
            &model.id,
            declared.unwrap_or(detected.image_input),
            images,
            &mut request,
        )
        .map_err(|fragment| format!("{label} {fragment}"))?;
        let opted_in = model
            .compat
            .as_ref()
            .and_then(|compat| compat.get("sendImageOptInHeader"))
            .and_then(JsonValue::as_bool)
            .unwrap_or(detected.send_image_opt_in_header);
        if opted_in {
            // `{...IMAGE_OPT_IN_HEADERS, ...options?.headers}`: the opt-in comes first, so the
            // caller's own headers can override it.
            let mut headers = dpi_ai_core::json::OrderedMap::new();
            headers.insert("TypeSafe-Danger-Zone-Images", Some("true".to_string()));
            if let Some(caller) = options.and_then(|options| options.request.headers.as_ref()) {
                for (name, value) in caller.iter_in_property_order() {
                    headers.insert(name, value.clone());
                }
            }
            let mut next = call_options.unwrap_or_default();
            next.request.headers = Some(headers);
            call_options = Some(next);
        }
    }

    let body = transport.payload(model, &request);
    let decoded = post_classifier_request(
        label,
        &transport.url(model),
        model,
        &body,
        call_options.as_ref(),
        call,
        &[],
    )
    .await
    .map_err(|error| {
        format_provider_error(
            &normalize_provider_error(&error),
            Some(&format!("{label} error")),
        )
    })?;

    let result = transport.output(&decoded)?;
    let response_id = result
        .get("id")
        .and_then(JsonValue::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let usage = parse_classifier_usage(result.get("usage"), model).map(|mut usage| {
        if is_openrouter_model(model.provider.as_str(), &model.base_url)
            && let Some(reported) = result.get("usage")
        {
            apply_reported_cost(&mut usage, &reported_cost_of(reported));
        }
        usage
    });
    Ok(SystemOneAnswer {
        output: result,
        usage,
        response_id,
    })
}

/// OpenRouter's usage accounting, read from the usage object.
///
/// The original casts `result.usage as OpenRouterUsageAccounting`; `compat` and the usage body are
/// untyped JSON here, so the same three members are read by name.
fn reported_cost_of(usage: &JsonValue) -> ReportedCost {
    let number =
        |value: Option<&JsonValue>| value.and_then(JsonValue::as_number).map(JsNumber::get);
    let details = usage.get("cost_details");
    ReportedCost {
        cost: number(usage.get("cost")),
        is_byok: usage.get("is_byok").and_then(JsonValue::as_bool),
        details: details.map(|details| UpstreamDetails {
            upstream_inference_cost: number(details.get("upstream_inference_cost")),
            upstream_inference_prompt_cost: number(details.get("upstream_inference_prompt_cost")),
            upstream_inference_completions_cost: number(
                details.get("upstream_inference_completions_cost"),
            ),
        }),
    }
}

/// `probabilities`: the distribution, each entry checked to be a finite number.
fn parse_probabilities(
    value: Option<&JsonValue>,
    id: &str,
) -> Result<OrderedMap<JsNumber>, SystemOneError> {
    let Some(object) = value.and_then(JsonValue::as_object) else {
        return Err(format!("returned invalid probabilities for {id}"));
    };
    let mut probabilities = OrderedMap::new();
    for (key, probability) in object.iter() {
        let Some(number) = probability.as_number() else {
            return Err(format!("returned an invalid probability for {id}.{key}"));
        };
        probabilities.insert(key.to_string(), number);
    }
    Ok(probabilities)
}

/// `requiredNumber`.
fn required_number(value: Option<&JsonValue>, field: &str) -> Result<JsNumber, SystemOneError> {
    match value.and_then(JsonValue::as_number) {
        Some(number) if number.get().is_finite() => Ok(number),
        _ => Err(format!("returned an invalid {field}")),
    }
}

/// `parseAnswers`: every question answered, with a wire `noul` mapping back to a public `bool`.
///
/// The answer keeps the question's id order, and a question with no answer is a failure rather than
/// an omission - a caller reads `answers[id]` without checking.
pub fn parse_answers(
    value: Option<&JsonValue>,
    context: &ClassifierContext,
) -> Result<OrderedMap<ClassifierAnswer>, SystemOneError> {
    let Some(object) = value.and_then(JsonValue::as_object) else {
        return Err("returned an unexpected response".to_string());
    };
    let mut answers = OrderedMap::new();
    for (id, question) in context.questions.iter() {
        let Some(answer) = object.get(id).and_then(JsonValue::as_object) else {
            return Err(format!("did not return an answer for {id}"));
        };
        let tag = answer
            .get("type")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let parsed = match question {
            ClassifierQuestion::Choice(_) => {
                let Some(choice) = answer.get("choice").and_then(JsonValue::as_str) else {
                    return Err(format!("did not return a choice answer for {id}"));
                };
                if tag != "choice" {
                    return Err(format!("did not return a choice answer for {id}"));
                }
                ClassifierAnswer::Choice(ClassifierChoiceAnswer {
                    choice: choice.to_string(),
                    probabilities: parse_probabilities(answer.get("probabilities"), id)?,
                    confidence: required_number(
                        answer.get("confidence"),
                        &format!("confidence for {id}"),
                    )?,
                    extra: Default::default(),
                })
            }
            ClassifierQuestion::Score(_) => {
                if tag != "score" {
                    return Err(format!("did not return a score answer for {id}"));
                }
                ClassifierAnswer::Score(ClassifierScoreAnswer {
                    score: required_number(answer.get("score"), &format!("score for {id}"))?,
                    confidence: required_number(
                        answer.get("confidence"),
                        &format!("confidence for {id}"),
                    )?,
                    extra: Default::default(),
                })
            }
            ClassifierQuestion::Bool(_) => {
                // The wire calls a bool answer `noul`, and it carries the probability under that
                // name rather than `probability`.
                if tag != "noul" {
                    return Err(format!("did not return a bool answer for {id}"));
                }
                ClassifierAnswer::Bool(ClassifierBoolAnswer {
                    probability: required_number(
                        answer.get("noul"),
                        &format!("probability for {id}"),
                    )?,
                    extra: Default::default(),
                })
            }
        };
        answers.insert(id, parsed);
    }
    Ok(answers)
}

/// Fields `ClassifierChoiceQuestion` needs to render its criteria as the wire's plain map.
trait ChoiceCriteria {
    fn criteria_to_object(&self) -> JsonObject;
}

impl ChoiceCriteria for dpi_ai_core::ClassifierChoiceQuestion {
    fn criteria_to_object(&self) -> JsonObject {
        let mut object = JsonObject::new();
        for (name, meaning) in self.criteria.iter() {
            object.insert(name, JsonValue::from(meaning.clone()));
        }
        object
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> ClassifierContext {
        serde_json::from_str(
            r#"{"state":{"text":"hi"},"questions":{
                "sentiment":{"type":"choice","instructions":"pick",
                    "criteria":{"good":"n","bad":"m"}},
                "quality":{"type":"score","instructions":"grade","criteria":["low","high"]},
                "spam":{"type":"bool","instructions":"is spam",
                    "criteria":{"true":"t","false":"f"}}}}"#,
        )
        .expect("context parses")
    }

    fn png() -> ClassifierImage {
        ClassifierImage {
            block_type: "image".to_string(),
            data: "QUJD".to_string(),
            media_type: "image/png".to_string(),
            extra: Default::default(),
        }
    }

    fn jpeg() -> ClassifierImage {
        ClassifierImage {
            data: "R0hJ".to_string(),
            media_type: "image/jpeg".to_string(),
            ..png()
        }
    }

    fn webp() -> ClassifierImage {
        ClassifierImage {
            data: "REVG".to_string(),
            media_type: "image/webp".to_string(),
            ..png()
        }
    }

    #[test]
    fn a_bool_question_is_sent_as_noul_and_keeps_its_criteria() {
        let request = wire_request(&context());
        let spam = request
            .questions
            .get("spam")
            .and_then(JsonValue::as_object)
            .expect("the spam question");
        assert_eq!(spam.get("type").and_then(JsonValue::as_str), Some("noul"));
        let criteria = spam
            .get("criteria")
            .and_then(JsonValue::as_object)
            .expect("criteria");
        assert_eq!(criteria.get("true").and_then(JsonValue::as_str), Some("t"));
        assert_eq!(criteria.get("false").and_then(JsonValue::as_str), Some("f"));
    }

    #[test]
    fn a_state_without_images_is_sent_as_an_object() {
        let request = wire_request(&context());
        assert!(request.state.as_object().is_some(), "not wrapped in a list");
        assert!(request.images.is_none());
        assert!(request.assets.is_none());
    }

    /// The recorded body: names before the state, and the assets map keyed by those names.
    #[test]
    fn the_assets_form_prepends_the_names_and_attaches_the_assets() {
        let mut request = wire_request(&context());
        add_images(
            "@cf/cloudflare/clef",
            ImageInput::Assets,
            &[png(), jpeg()],
            &mut request,
        )
        .expect("accepts");
        let body = JsonValue::Object(body_of(&request)).to_json_text();
        assert_eq!(
            body,
            concat!(
                r#"{"state":["<image-1>","<image-2>",{"text":"hi"}],"questions":{"#,
                r#""sentiment":{"type":"choice","instructions":"pick","#,
                r#""criteria":{"good":"n","bad":"m"}},"#,
                r#""quality":{"type":"score","instructions":"grade","criteria":["low","high"]},"#,
                r#""spam":{"type":"noul","instructions":"is spam","#,
                r#""criteria":{"true":"t","false":"f"}}},"#,
                r#""assets":{"<image-1>":{"type":"image","format":"png","data_base64":"QUJD"},"#,
                r#""<image-2>":{"type":"image","format":"jpeg","data_base64":"R0hJ"}}}"#
            )
        );
    }

    #[test]
    fn the_images_form_leaves_the_state_alone_and_lists_data_urls() {
        let mut request = wire_request(&context());
        add_images(
            "@cf/cloudflare/clef",
            ImageInput::Images,
            &[png(), webp()],
            &mut request,
        )
        .expect("accepts");
        assert!(
            request.state.as_object().is_some(),
            "the state is not wrapped"
        );
        assert_eq!(
            request.images.as_deref(),
            Some(
                [
                    "data:image/png;base64,QUJD".to_string(),
                    "data:image/webp;base64,REVG".to_string()
                ]
                .as_slice()
            )
        );
    }

    #[test]
    fn the_state_image_urls_form_prepends_image_parts() {
        let mut request = wire_request(&context());
        add_images(
            "@cf/cloudflare/clef",
            ImageInput::StateImageUrls,
            &[png()],
            &mut request,
        )
        .expect("accepts");
        let body = JsonValue::Object(body_of(&request)).to_json_text();
        assert!(
            body.starts_with(
                r#"{"state":[{"type":"image_url","image_url":{"url":"data:image/png;base64,QUJD"}},{"text":"hi"}],"#
            ),
            "{body}"
        );
    }

    #[test]
    fn the_images_form_refuses_more_than_four() {
        let images: Vec<ClassifierImage> = (0..5).map(|_| png()).collect();
        let mut request = wire_request(&context());
        assert_eq!(
            add_images(
                "@cf/cloudflare/clef",
                ImageInput::Images,
                &images,
                &mut request
            )
            .expect_err("refuses"),
            "accepts at most 4 images for @cf/cloudflare/clef, got 5"
        );
    }

    #[test]
    fn the_assets_form_refuses_a_webp() {
        let mut request = wire_request(&context());
        assert_eq!(
            add_images(
                "@cf/cloudflare/clef",
                ImageInput::Assets,
                &[webp()],
                &mut request
            )
            .expect_err("refuses"),
            "accepts PNG and JPEG images for @cf/cloudflare/clef, got image/webp"
        );
    }

    #[test]
    fn the_images_form_refuses_an_unknown_media_type() {
        let mut request = wire_request(&context());
        let gif = ClassifierImage {
            media_type: "image/gif".to_string(),
            ..png()
        };
        assert_eq!(
            add_images(
                "@cf/cloudflare/clef",
                ImageInput::Images,
                &[gif],
                &mut request
            )
            .expect_err("refuses"),
            "accepts PNG, JPEG, and WebP images for @cf/cloudflare/clef, got image/gif"
        );
    }

    #[test]
    fn the_state_image_urls_form_accepts_any_media_type() {
        let mut request = wire_request(&context());
        let gif = ClassifierImage {
            media_type: "image/gif".to_string(),
            ..png()
        };
        add_images(
            "@cf/cloudflare/clef",
            ImageInput::StateImageUrls,
            &[gif],
            &mut request,
        )
        .expect("the serving model validates, not this form");
    }

    /// Measured: the wire answers a `bool` question as `{type:"noul", noul:…}`, and the public shape
    /// is `{type:"bool", probability:…}`.
    #[test]
    fn a_noul_answer_maps_back_to_a_bool() {
        let answers = parse_answers(
            Some(
                &JsonValue::parse(
                    r#"{"sentiment":{"type":"choice","choice":"good",
                        "probabilities":{"good":0.9,"bad":0.1},"confidence":0.9},
                       "quality":{"type":"score","score":1,"confidence":0.5},
                       "spam":{"type":"noul","noul":0.25}}"#,
                )
                .expect("parses"),
            ),
            &context(),
        )
        .expect("parses");
        let Some(ClassifierAnswer::Bool(answer)) = answers.get("spam") else {
            panic!("a bool answer");
        };
        assert_eq!(answer.probability.get(), 0.25);
    }

    #[test]
    fn a_bool_answer_tagged_bool_is_refused() {
        // The wire calls it `noul`; `bool` means the service answered a different protocol.
        let single: ClassifierContext = serde_json::from_str(
            r#"{"state":{},"questions":{"spam":{"type":"bool","instructions":"i",
                "criteria":{"true":"t","false":"f"}}}}"#,
        )
        .expect("parses");
        assert_eq!(
            parse_answers(
                Some(
                    &JsonValue::parse(r#"{"spam":{"type":"bool","probability":0.5}}"#)
                        .expect("parses")
                ),
                &single,
            )
            .expect_err("refuses"),
            "did not return a bool answer for spam"
        );
    }

    #[test]
    fn a_missing_answer_is_refused() {
        assert_eq!(
            parse_answers(Some(&JsonValue::parse("{}").expect("parses")), &context())
                .expect_err("refuses"),
            "did not return an answer for sentiment"
        );
    }
}
