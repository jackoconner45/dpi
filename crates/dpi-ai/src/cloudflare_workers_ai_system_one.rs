// The Cloudflare Workers AI System One transport: `api/cloudflare-workers-ai-system-one.ts`.
//
// System One models on the Workers AI REST endpoint: `POST <base>/run` with `{model, input}`. The REST
// API wraps the model output in Cloudflare's own envelope, and the envelope has two shapes:
//
//   third-party models (`typesafe/jev`)   `{success, result: {state: "Completed", result: {answers, usage}}}`
//   Cloudflare-hosted models (`@cf/cloudflare/clef`)
//                                         `{success, result: {model, answers, usage}}`
//
// which is why the output reader checks for `answers` before it looks at `state`: a direct result is
// the output, a run record's `result` is.
//
// Clef models take images as an `images` list of data URLs; TypeSafe's models take them as System One
// `assets`, without TypeSafe's opt-in header. The catalog can say which (`compat.imageInput`); the id
// check here only covers models that do not.
//
// Everything else - the wire body, the answers, the usage - is [`crate::system_one::classify_system_one`].

use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::{
    ClassifierApi, ClassifierContext, ClassifierModel, ClassifierResult, DpiDecisionOptions,
};

use crate::classifier_shared::ClassifierCall;
use crate::system_one::{
    ImageInput, ResolvedSystemOneCompat, SystemOneError, SystemOneTransport, WireRequest, body_of,
    classify_system_one,
};

/// The api id this transport implements.
pub const API: &str = "cloudflare-workers-ai-system-one";

/// The service name every message from this transport carries.
pub const LABEL: &str = "Cloudflare Workers AI";

/// The model id prefix whose images Clef-style `images` lists serve.
const CLEF_MODEL_PREFIX: &str = "@cf/cloudflare/clef";

/// `cloudflareErrorMessage`: Cloudflare's `errors` array, folded into one line.
///
/// A non-array, or an array with no usable `message`, falls back to the generic line rather than
/// printing the raw value.
#[must_use]
pub fn cloudflare_error_message(errors: Option<&JsonValue>) -> String {
    if let Some(entries) = errors.and_then(JsonValue::as_array) {
        let messages: Vec<&str> = entries
            .iter()
            .filter_map(|error| error.get("message").and_then(JsonValue::as_str))
            .collect();
        if !messages.is_empty() {
            return format!("{LABEL} error: {}", messages.join("; "));
        }
    }
    format!("{LABEL} request failed")
}

/// The transport, as `SystemOneTransport`.
pub struct WorkersAiTransport;

impl SystemOneTransport for WorkersAiTransport {
    fn api(&self) -> &ClassifierApi {
        static API_ID: std::sync::OnceLock<ClassifierApi> = std::sync::OnceLock::new();
        API_ID.get_or_init(|| ClassifierApi::from(API))
    }

    fn label(&self) -> &'static str {
        LABEL
    }

    fn detect_compat(&self, model: &ClassifierModel) -> ResolvedSystemOneCompat {
        ResolvedSystemOneCompat {
            image_input: if model.id.starts_with(CLEF_MODEL_PREFIX) {
                ImageInput::Images
            } else {
                ImageInput::Assets
            },
            send_image_opt_in_header: false,
        }
    }

    /// `new URL("run", `${baseUrl.replace(/\/+$/u, "")}/`)`: the base's trailing slashes are dropped
    /// and `run` is appended under it.
    fn url(&self, model: &ClassifierModel) -> String {
        format!("{}/run", model.base_url.trim_end_matches('/'))
    }

    fn payload(&self, model: &ClassifierModel, request: &WireRequest) -> JsonObject {
        let mut payload = JsonObject::new();
        payload.insert("model", JsonValue::from(model.id.clone()));
        payload.insert("input", JsonValue::Object(body_of(request)));
        payload
    }

    fn output(&self, body: &JsonValue) -> Result<JsonValue, SystemOneError> {
        if body.as_object().is_none() {
            return Err(format!("{LABEL} returned an unexpected response"));
        }
        if body.get("success").and_then(JsonValue::as_bool) == Some(false) {
            return Err(cloudflare_error_message(body.get("errors")));
        }
        let Some(result) = body
            .get("result")
            .filter(|value| value.as_object().is_some())
        else {
            return Err(format!("{LABEL} returned an unexpected response"));
        };
        if result.get("answers").is_some() {
            return Ok(result.clone());
        }
        if result.get("state").and_then(JsonValue::as_str) != Some("Completed") {
            // `String(result.state)`: a missing state is the string `undefined`.
            let state = match result.get("state") {
                None | Some(JsonValue::Null) => "undefined".to_string(),
                Some(JsonValue::String(state)) => state.clone(),
                Some(other) => other.to_json_text(),
            };
            return Err(format!("{LABEL} run did not complete (state: {state})"));
        }
        let Some(run) = result
            .get("result")
            .filter(|value| value.as_object().is_some())
        else {
            return Err(format!("{LABEL} returned an unexpected response"));
        };
        Ok(run.clone())
    }
}

/// A `classify` bound to one transport, as the provider registry holds it.
#[must_use]
pub fn classify_member(call: ClassifierCall) -> crate::provider_registry::ClassifyMember {
    static TRANSPORT: WorkersAiTransport = WorkersAiTransport;
    std::sync::Arc::new(move |model, context, options| {
        let mut call = call.clone();
        call.timestamp = now_millis();
        let model = model.clone();
        let context = context.clone();
        Box::pin(async move {
            classify_system_one(&TRANSPORT, &model, &context, options.as_ref(), &call).await
        }) as std::pin::Pin<Box<dyn std::future::Future<Output = ClassifierResult> + Send>>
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

/// `classify`: Workers AI System One classification.
///
/// Public `bool` questions travel as the wire-level `noul`, and come back mapped to `bool`, because
/// the mapping is the shared driver's, not this transport's.
pub async fn classify(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: Option<&DpiDecisionOptions>,
    call: &ClassifierCall,
) -> ClassifierResult {
    classify_system_one(&WorkersAiTransport, model, context, options, call).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str) -> ClassifierModel {
        serde_json::from_str(&format!(
            r#"{{"type":"classifier","id":"{id}","name":"N","api":"cloudflare-workers-ai-system-one",
                "provider":"cloudflare-workers-ai","baseUrl":"https://cf.test/ai","input":["text","image"],
                "cost":{{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}},"contextWindow":8000}}"#
        ))
        .expect("model")
    }

    #[test]
    fn the_run_url_drops_every_trailing_slash() {
        let mut with_slashes = model("m");
        with_slashes.base_url = "https://cf.test/ai///".to_string();
        assert_eq!(
            WorkersAiTransport.url(&with_slashes),
            "https://cf.test/ai/run"
        );
    }

    #[test]
    fn clef_models_take_images_lists_and_the_others_assets() {
        assert_eq!(
            WorkersAiTransport
                .detect_compat(&model("@cf/cloudflare/clef"))
                .image_input,
            ImageInput::Images
        );
        assert_eq!(
            WorkersAiTransport
                .detect_compat(&model("typesafe/jev"))
                .image_input,
            ImageInput::Assets
        );
    }

    #[test]
    fn a_direct_result_is_the_output() {
        let body = JsonValue::parse(r#"{"success":true,"result":{"model":"clef","answers":{}}}"#)
            .expect("parses");
        assert_eq!(
            WorkersAiTransport.output(&body).expect("output"),
            JsonValue::parse(r#"{"model":"clef","answers":{}}"#).expect("parses")
        );
    }

    #[test]
    fn a_run_record_is_unwrapped_once() {
        let body = JsonValue::parse(
            r#"{"success":true,"result":{"state":"Completed","result":{"answers":{},"usage":{}}}}"#,
        )
        .expect("parses");
        assert_eq!(
            WorkersAiTransport.output(&body).expect("output"),
            JsonValue::parse(r#"{"answers":{},"usage":{}}"#).expect("parses")
        );
    }

    #[test]
    fn an_incomplete_run_names_its_state() {
        let body =
            JsonValue::parse(r#"{"success":true,"result":{"state":"Queued"}}"#).expect("parses");
        assert_eq!(
            WorkersAiTransport.output(&body).expect_err("refuses"),
            "Cloudflare Workers AI run did not complete (state: Queued)"
        );
        let missing = JsonValue::parse(r#"{"success":true,"result":{}}"#).expect("parses");
        assert_eq!(
            WorkersAiTransport.output(&missing).expect_err("refuses"),
            "Cloudflare Workers AI run did not complete (state: undefined)"
        );
    }

    #[test]
    fn failures_carry_cloudflares_own_messages() {
        let body = JsonValue::parse(
            r#"{"success":false,"errors":[{"message":"first"},{"code":1},{"message":"second"}]}"#,
        )
        .expect("parses");
        assert_eq!(
            WorkersAiTransport.output(&body).expect_err("refuses"),
            "Cloudflare Workers AI error: first; second"
        );
        let empty = JsonValue::parse(r#"{"success":false,"errors":[]}"#).expect("parses");
        assert_eq!(
            WorkersAiTransport.output(&empty).expect_err("refuses"),
            "Cloudflare Workers AI request failed"
        );
    }

    #[test]
    fn a_response_without_a_result_is_unexpected() {
        for body in [
            r#""nope""#,
            r#"{"success":true}"#,
            r#"{"success":true,"result":null}"#,
            r#"{"success":true,"result":{"state":"Completed","result":"nope"}}"#,
        ] {
            assert_eq!(
                WorkersAiTransport
                    .output(&JsonValue::parse(body).expect("parses"))
                    .expect_err("refuses"),
                "Cloudflare Workers AI returned an unexpected response",
                "{body}"
            );
        }
    }

    #[test]
    fn the_payload_wraps_the_wire_request_as_input() {
        let context: ClassifierContext =
            serde_json::from_str(r#"{"state":{"text":"hi"},"questions":{}}"#).expect("context");
        let request = crate::system_one::wire_request(&context);
        let payload = WorkersAiTransport.payload(&model("typesafe/jev"), &request);
        assert_eq!(
            JsonValue::Object(payload).to_json_text(),
            r#"{"model":"typesafe/jev","input":{"state":{"text":"hi"},"questions":{}}}"#
        );
    }
}
