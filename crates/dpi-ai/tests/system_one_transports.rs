// Oracle for the two system-one transports.
//
// `tools/suites/ai_system_one_transports.mjs` runs the real `api/cloudflare-workers-ai-system-one.ts`
// and `api/typesafe-system-one.ts` against a scripted `fetch` and records, per scenario: the model,
// the context, the options, the reply it was answered with, the request the transport built, and the
// `ClassifierResult` it reported. This replays each scenario through the port.
//
// What the fixture pins is what each transport owns: the URL, the body envelope, the image form (which
// changes the body's shape, not just a field), the opt-in header, the output unwrapping, and every
// refusal message verbatim. The answers themselves are the shared `noul` mapping, already pinned by
// `system_one.rs`'s own tests and the `system_one.json` fixture.
//
// The `x-stainless-*` rule from the OpenAI oracle does not apply here: a classifier builds its own
// request rather than going through an SDK, so every header the fixture records is the adapter's.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai::classifier_shared::ClassifierCall;
use dpi_ai::cloudflare_workers_ai_system_one;
use dpi_ai::headers::Headers;
use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai::typesafe_system_one;
use dpi_ai_core::{ClassifierContext, ClassifierModel, DpiDecisionOptions, RequestHooks, Runtime};
use serde_json::Value;
use tokio::sync::mpsc;

fn fixture_text() -> String {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/system_one_transports.json"
    );
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"))
}

fn fixture() -> Value {
    serde_json::from_str(&fixture_text()).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

struct ScriptedClient {
    status: u16,
    body: String,
    sent: Mutex<Vec<HttpRequest>>,
}

#[async_trait]
impl HttpClient for ScriptedClient {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.sent.lock().expect("not poisoned").push(request);
        let (sender, receiver) = mpsc::channel(1);
        let body = self.body.clone().into_bytes();
        tokio::spawn(async move {
            let _ = sender.send(Ok(body)).await;
        });
        Ok(HttpResponse {
            status: self.status,
            status_text: String::new(),
            headers: Headers::new(),
            body: BodyStream::from(receiver),
        })
    }
}

/// The platform description the recorded `User-Agent` was built from.
fn runtime() -> Runtime {
    Runtime::new("linux", "x64", Some(("node", "v26.7.0")))
}

/// A fixture sub-document as the original wrote it, key order included.
///
/// `serde_json::Value`'s object is a `BTreeMap` here, so deserialising a typed value *through* one
/// sorts every nested object - which is invisible for a model and fatal for a request body, whose
/// question ids and choice criteria arrive in the caller's order. `dpi_ai_core::json::JsonValue` keeps
/// that order, so every input is read from its text instead.
fn ordered_at<'a>(
    root: &'a dpi_ai_core::json::JsonValue,
    segments: &[&str],
) -> &'a dpi_ai_core::json::JsonValue {
    let mut value = root;
    for segment in segments {
        value = value
            .get(segment)
            .unwrap_or_else(|| panic!("{segment} is missing"));
    }
    value
}

fn model(value: &dpi_ai_core::json::JsonValue) -> ClassifierModel {
    serde_json::from_str(&value.to_json_text()).unwrap_or_else(|error| panic!("model: {error}"))
}

fn context(value: &dpi_ai_core::json::JsonValue) -> ClassifierContext {
    serde_json::from_str(&value.to_json_text()).unwrap_or_else(|error| panic!("context: {error}"))
}

fn options(value: &dpi_ai_core::json::JsonValue) -> Option<DpiDecisionOptions> {
    if value.is_null() {
        return None;
    }
    Some(
        serde_json::from_str(&value.to_json_text())
            .unwrap_or_else(|error| panic!("options: {error}")),
    )
}

/// One scenario, replayed.
struct Run {
    sent: Vec<HttpRequest>,
    result: Value,
}

async fn replay(name: &str, case: &Value, ordered: &dpi_ai_core::json::JsonValue, now: f64) -> Run {
    let status = case["responseStatus"].as_u64().expect("responseStatus");
    #[allow(clippy::cast_possible_truncation)]
    let status = status as u16;
    let client = Arc::new(ScriptedClient {
        status,
        body: case["replyText"].as_str().expect("replyText").to_string(),
        sent: Mutex::new(Vec::new()),
    });
    let call = ClassifierCall {
        http: Arc::clone(&client) as Arc<dyn HttpClient>,
        hooks: RequestHooks::default(),
        runtime: Some(runtime()),
        timestamp: now,
    };
    let scenario_model = model(ordered_at(ordered, &["scenarios", name, "model"]));
    let scenario_context = context(ordered_at(ordered, &["scenarios", name, "context"]));
    let scenario_options = options(ordered_at(ordered, &["scenarios", name, "options"]));
    let result = match case["transport"].as_str().expect("transport") {
        "workers" => {
            cloudflare_workers_ai_system_one::classify(
                &scenario_model,
                &scenario_context,
                scenario_options.as_ref(),
                &call,
            )
            .await
        }
        "typesafe" => {
            typesafe_system_one::classify(
                &scenario_model,
                &scenario_context,
                scenario_options.as_ref(),
                &call,
            )
            .await
        }
        other => panic!("{name}: unknown transport {other}"),
    };
    Run {
        sent: client.sent.lock().expect("not poisoned").clone(),
        result: serde_json::to_value(&result).expect("result serialises"),
    }
}

fn assert_request(name: &str, request: &HttpRequest, recorded: &Value) {
    assert_eq!(
        request.url,
        recorded["url"].as_str().expect("url"),
        "{name}: url"
    );
    assert_eq!(
        request.method,
        recorded["method"].as_str().expect("method"),
        "{name}: method"
    );
    assert_eq!(
        request.body,
        recorded["bodyText"].as_str().expect("bodyText"),
        "{name}: body"
    );
    let mut headers: Vec<(String, String)> = request
        .headers
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect();
    headers.sort();
    let mut recorded_headers: Vec<(String, String)> = recorded["headers"]
        .as_object()
        .expect("headers")
        .iter()
        .map(|(name, value)| {
            (
                name.to_ascii_lowercase(),
                value.as_str().expect("header value").to_string(),
            )
        })
        .collect();
    recorded_headers.sort();
    assert_eq!(headers, recorded_headers, "{name}: headers");
}

#[tokio::test]
async fn the_recorded_system_one_transport_scenarios_match() {
    let data = fixture();
    let ordered = dpi_ai_core::json::JsonValue::parse(&fixture_text()).expect("fixture parses");
    let now = data["fixedNow"].as_f64().expect("fixedNow");
    let scenarios = data["scenarios"].as_object().expect("scenarios");
    assert!(
        scenarios.len() >= 18,
        "the fixture lost scenarios: {}",
        scenarios.len()
    );
    for (name, case) in scenarios {
        let run = replay(name, case, &ordered, now).await;
        match case["request"].as_object() {
            None => assert!(
                run.sent.is_empty(),
                "{name}: a request was sent where none was"
            ),
            Some(recorded) => {
                assert!(!run.sent.is_empty(), "{name}: a request was expected");
                // A retryable status is attempted more than once, and every attempt is the same
                // request: the retry rebuilds nothing, so a difference would mean the second attempt
                // sent different bytes.
                let recorded = Value::Object(recorded.clone());
                for request in &run.sent {
                    assert_request(name, request, &recorded);
                }
            }
        }
        assert_eq!(run.result, case["result"], "{name}: result");
    }
}

/// The image form is the one decision that changes the body's shape rather than a field, so its three
/// variants are asserted by name as well as through the per-scenario body comparison above.
#[test]
fn the_three_image_forms_put_images_in_three_places() {
    let data = fixture();
    let scenarios = data["scenarios"].as_object().expect("scenarios");
    let body = |name: &str| {
        scenarios[name]["request"]["bodyText"]
            .as_str()
            .unwrap_or_else(|| panic!("{name}: a request"))
            .to_string()
    };

    // Clef: a sibling `images` list, state untouched.
    let clef = body("workers_clef_images");
    assert!(
        clef.contains(r#""state":{"text":"hi"}"#),
        "the state is not wrapped: {clef}"
    );
    assert!(
        clef.contains(r#""images":["data:image/png;base64,QUJD","data:image/webp;base64,REVG"]"#),
        "{clef}"
    );

    // TypeSafe: assets keyed by names that are prepended to the state.
    let assets = body("typesafe_assets");
    assert!(
        assets.contains(r#""state":["<image-1>",{"text":"hi"}]"#),
        "{assets}"
    );
    assert!(
        assets.contains(
            r#""assets":{"<image-1>":{"type":"image","format":"png","data_base64":"QUJD"}}"#
        ),
        "{assets}"
    );

    // OpenRouter: image parts in the state.
    let state_urls = body("typesafe_openrouter_state_urls");
    assert!(
        state_urls.contains(
            r#""state":[{"type":"image_url","image_url":{"url":"data:image/png;base64,QUJD"}},{"text":"hi"}]"#
        ),
        "{state_urls}"
    );
}
