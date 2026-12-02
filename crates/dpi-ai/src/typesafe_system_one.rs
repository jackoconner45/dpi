// TypeSafe's native System One transport: `api/typesafe-system-one.ts`.
//
// The protocol TypeSafe serves, and the one OpenRouter serves too, which is why both providers use this
// api with different base URLs and why `isOpenRouterModel` decides the image form:
//
//   TypeSafe    images as `assets`, which are experimental and need the `TypeSafe-Danger-Zone-Images`
//               opt-in header; without it the API answers 400.
//   OpenRouter  `assets` are dropped silently, so images travel as `image_url` parts in the state.
//
// Models behind a proxy that hides both the provider id and the OpenRouter host must set
// `compat.imageInput`, which this transport reads first.
//
// The response *is* the System One output - no envelope to unwrap - so `output` only refuses a
// non-object.

use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::{
    ClassifierApi, ClassifierContext, ClassifierModel, ClassifierResult, DpiDecisionOptions,
};

use crate::classifier_shared::ClassifierCall;
use crate::openrouter_cost::is_openrouter_model;
use crate::system_one::{
    ImageInput, ResolvedSystemOneCompat, SystemOneError, SystemOneTransport, WireRequest, body_of,
    classify_system_one,
};

/// The api id this transport implements.
pub const API: &str = "typesafe-system-one";

/// The service name every message from this transport carries.
pub const LABEL: &str = "System One API";

/// The transport, as `SystemOneTransport`.
pub struct TypesafeTransport;

impl SystemOneTransport for TypesafeTransport {
    fn api(&self) -> &ClassifierApi {
        static API_ID: std::sync::OnceLock<ClassifierApi> = std::sync::OnceLock::new();
        API_ID.get_or_init(|| ClassifierApi::from(API))
    }

    fn label(&self) -> &'static str {
        LABEL
    }

    fn detect_compat(&self, model: &ClassifierModel) -> ResolvedSystemOneCompat {
        if is_openrouter_model(model.provider.as_str(), &model.base_url) {
            ResolvedSystemOneCompat {
                image_input: ImageInput::StateImageUrls,
                send_image_opt_in_header: false,
            }
        } else {
            ResolvedSystemOneCompat {
                image_input: ImageInput::Assets,
                send_image_opt_in_header: true,
            }
        }
    }

    /// `new URL("systemone", `${baseUrl.replace(/\/+$/u, "")}/`)`.
    fn url(&self, model: &ClassifierModel) -> String {
        format!("{}/systemone", model.base_url.trim_end_matches('/'))
    }

    /// `{model: model.id, ...request}`: the model id first, then the wire request's own members in
    /// their order.
    fn payload(&self, model: &ClassifierModel, request: &WireRequest) -> JsonObject {
        let mut payload = JsonObject::new();
        payload.insert("model", JsonValue::from(model.id.clone()));
        for (name, value) in body_of(request).iter_in_property_order() {
            payload.insert(name, value.clone());
        }
        payload
    }

    fn output(&self, body: &JsonValue) -> Result<JsonValue, SystemOneError> {
        if body.as_object().is_none() {
            return Err(format!("{LABEL} returned an unexpected response"));
        }
        Ok(body.clone())
    }
}

/// A `classify` bound to one transport, as the provider registry holds it.
#[must_use]
pub fn classify_member(call: ClassifierCall) -> crate::provider_registry::ClassifyMember {
    static TRANSPORT: TypesafeTransport = TypesafeTransport;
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

/// `classify`: TypeSafe System One classification.
///
/// Public `bool` questions travel as the wire-level `noul` and come back mapped to `bool`; that
/// mapping, the image forms and the usage split are the shared driver's.
pub async fn classify(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: Option<&DpiDecisionOptions>,
    call: &ClassifierCall,
) -> ClassifierResult {
    classify_system_one(&TypesafeTransport, model, context, options, call).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider: &str, base_url: &str) -> ClassifierModel {
        serde_json::from_str(&format!(
            r#"{{"type":"classifier","id":"jev","name":"Jev","api":"typesafe-system-one",
                "provider":"{provider}","baseUrl":"{base_url}","input":["text","image"],
                "cost":{{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}},"contextWindow":8000}}"#
        ))
        .expect("model")
    }

    #[test]
    fn the_url_is_the_base_then_systemone() {
        assert_eq!(
            TypesafeTransport.url(&model("typesafe", "https://typesafe.test/api//")),
            "https://typesafe.test/api/systemone"
        );
    }

    #[test]
    fn openrouter_models_take_state_image_urls_and_need_no_opt_in_header() {
        let detected =
            TypesafeTransport.detect_compat(&model("openrouter", "https://openrouter.ai/api/v1"));
        assert_eq!(detected.image_input, ImageInput::StateImageUrls);
        assert!(!detected.send_image_opt_in_header);
    }

    #[test]
    fn every_other_model_takes_assets_and_opts_in() {
        let detected = TypesafeTransport.detect_compat(&model("typesafe", "https://typesafe.test"));
        assert_eq!(detected.image_input, ImageInput::Assets);
        assert!(detected.send_image_opt_in_header);
    }

    #[test]
    fn the_payload_puts_the_model_id_before_the_wire_members() {
        let context: ClassifierContext =
            serde_json::from_str(r#"{"state":{"text":"hi"},"questions":{}}"#).expect("context");
        let payload = TypesafeTransport.payload(
            &model("typesafe", "https://typesafe.test"),
            &crate::system_one::wire_request(&context),
        );
        assert_eq!(
            JsonValue::Object(payload).to_json_text(),
            r#"{"model":"jev","state":{"text":"hi"},"questions":{}}"#
        );
    }

    #[test]
    fn a_non_object_response_is_unexpected() {
        assert_eq!(
            TypesafeTransport
                .output(&JsonValue::parse(r#"["nope"]"#).expect("parses"))
                .expect_err("refuses"),
            "System One API returned an unexpected response"
        );
    }
}
