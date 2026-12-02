// Oracle for the Vertex adapter.
//
// `tools/suites/ai_google_vertex.mjs` runs the real `api/google-vertex.ts` with a scripted `fetch` and
// records, per scenario: the request it built (URL, header order, body bytes), every event, and the
// terminal message. This replays each scenario through the port and compares the same things, with the
// body compared as text because that is what Vertex receives.
//
// Three recorded details are the reason the comparison is written the way it is:
//
//   * **The body's key order is the contract, and Vertex's converters order it differently.** A
//     `functionCall` keeps the caller's `{"name","args","id"}` where Gemini writes `{"args","id","name"}`,
//     and a `functionResponse` is `{"id","name","parts","response"}` against Gemini's
//     `{"name","response","parts","id"}`. A `serde_json::Value` round trip would sort both, so every
//     scenario's context is read from the fixture *text* through `dpi_ai_core::json::JsonValue`.
//   * **The tool-call counter is process-global.** A `functionCall` without an id gets
//     `<name>_<Date.now()>_<n>` from a module-level counter that never resets, so the recorded ids
//     depend on how many ids the suite had already minted. The scenarios therefore run in one test in
//     the fixture's declared order, with the counter reset once, exactly as the suite ran them.
//   * **`partial` is the shared mutable response.** The original pushes a reference to one object into
//     every event and its queue copies on drain, so a recorded `text_start` already carries the
//     turn's full text. `PARTIAL_ALIASING_CASES` names exactly the scenarios where that happens and is
//     asserted in both directions.

use std::sync::{Arc, Mutex};

use dpi_ai::clock::{Clock, FixedClock};
use dpi_ai::google_vertex::{self, GoogleVertexRequest};
use dpi_ai::headers::Headers;
use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai_core::{Context, GoogleVertexOptions, Model, RequestHooks, Runtime};
use serde_json::Value;
use tokio::sync::mpsc;

fn fixture_text() -> String {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/google_vertex.json"
    );
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"))
}

fn fixture() -> Value {
    serde_json::from_str(&fixture_text()).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

/// A fixture sub-document as the original wrote it, key order included.
///
/// `serde_json::Value`'s object is a `BTreeMap` here, so reading text into a `Value` and then
/// deserialising a typed struct *through* it sorts every nested object. That is invisible for scalars
/// and fatal for a JSON Schema, whose key order is the request body. `dpi_ai_core::JsonValue` keeps the
/// order, so a typed value is read from its text instead.
fn ordered_context(text: &str, pointer: &str) -> Context {
    let ordered = dpi_ai_core::json::JsonValue::parse(text)
        .unwrap_or_else(|error| panic!("parse fixture: {error}"));
    let mut value = &ordered;
    for segment in pointer.split('.') {
        value = value
            .get(segment)
            .unwrap_or_else(|| panic!("{pointer}: no {segment}"));
    }
    let document = value.to_json_text();
    serde_json::from_str(&document).unwrap_or_else(|error| panic!("{pointer}: {error}"))
}

/// The scenario names in the order the suite ran them.
fn scenario_order(text: &str) -> Vec<String> {
    let ordered = dpi_ai_core::json::JsonValue::parse(text).expect("fixture parses");
    ordered
        .get("scenarios")
        .and_then(dpi_ai_core::json::JsonValue::as_object)
        .expect("scenarios")
        .keys()
        .map(str::to_string)
        .collect()
}

/// The base64 of a recorded response chunk, decoded.
fn decode_base64(text: &str) -> Vec<u8> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bits = 0u32;
    let mut count = 0u32;
    let mut bytes = Vec::new();
    for byte in text.bytes() {
        if byte == b'=' {
            break;
        }
        let Some(index) = ALPHABET.iter().position(|candidate| *candidate == byte) else {
            continue;
        };
        bits = (bits << 6) | index as u32;
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count) as u8);
        }
    }
    bytes
}

struct ScriptedClient {
    status: u16,
    status_text: String,
    headers: Headers,
    chunks: Vec<Vec<u8>>,
    sent: Mutex<Vec<HttpRequest>>,
}

impl ScriptedClient {
    fn sent(&self) -> Vec<HttpRequest> {
        self.sent.lock().expect("not poisoned").clone()
    }
}

#[async_trait::async_trait]
impl HttpClient for ScriptedClient {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.sent.lock().expect("not poisoned").push(request);
        let (sender, receiver) = mpsc::channel(8);
        let chunks = self.chunks.clone();
        tokio::spawn(async move {
            for chunk in chunks {
                if sender.send(Ok(chunk)).await.is_err() {
                    return;
                }
            }
        });
        Ok(HttpResponse {
            status: self.status,
            status_text: self.status_text.clone(),
            headers: self.headers.clone(),
            body: BodyStream::from(receiver),
        })
    }
}

struct Fixture {
    data: Value,
    text: String,
    context: Context,
    clock: Clock,
}

impl Fixture {
    fn load() -> Self {
        let text = fixture_text();
        let data = fixture();
        let fixed = data["fixedNow"].as_f64().expect("fixedNow");
        let context = ordered_context(&text, "context");
        Self {
            data,
            text,
            context,
            clock: FixedClock::new(fixed).clock(),
        }
    }

    fn scenario(&self, name: &str) -> &Value {
        &self.data["scenarios"][name]
    }

    /// The model a scenario ran with: the recorded base model with the scenario's overrides applied.
    fn model(&self, name: &str) -> Model {
        let mut value = self.data["model"].clone();
        if let Some(overrides) = self.data["modelOverrides"].get(name) {
            merge(&mut value, overrides);
        }
        serde_json::from_value(value).unwrap_or_else(|error| panic!("model: {error}"))
    }

    fn chunks(&self, case: &Value) -> Vec<Vec<u8>> {
        case["responseChunks"]
            .as_array()
            .expect("responseChunks")
            .iter()
            .map(|chunk| decode_base64(chunk.as_str().expect("chunk")))
            .collect()
    }

    fn response_headers(&self, case: &Value) -> Headers {
        let mut headers = Headers::new();
        if let Some(record) = case["responseHeaders"].as_object() {
            for (name, value) in record {
                headers.set(name, value.as_str().expect("header value"));
            }
        }
        headers
    }

    async fn run(&self, name: &str, case: &Value) -> Run {
        let client = Arc::new(ScriptedClient {
            status: u16::try_from(case["responseStatus"].as_u64().expect("responseStatus"))
                .expect("a status fits"),
            status_text: case["responseStatusText"]
                .as_str()
                .expect("responseStatusText")
                .to_string(),
            headers: self.response_headers(case),
            chunks: self.chunks(case),
            sent: Mutex::new(Vec::new()),
        });
        let request = GoogleVertexRequest {
            http: client.clone(),
            clock: self.clock.clone(),
            hooks: RequestHooks::default(),
            runtime: Some(runtime()),
        };
        // A `simple` case records `SimpleStreamOptions`, which the original runs through
        // `streamSimple`; only that path derives the thinking config from the level.
        let model = self.model(name);
        let options: Option<GoogleVertexOptions> = if case["simple"].as_bool().unwrap_or(false) {
            let simple: dpi_ai_core::SimpleStreamOptions =
                serde_json::from_value(case["options"].clone()).expect("simple options");
            Some(google_vertex::simple_options(&model, &simple, 0.0).expect("a supported level"))
        } else if case["options"].is_null() {
            None
        } else {
            Some(
                serde_json::from_value(case["options"].clone())
                    .unwrap_or_else(|error| panic!("options: {error}")),
            )
        };
        let context: Context = match case.get("context") {
            Some(value) if !value.is_null() => {
                ordered_context(&self.text, &format!("scenarios.{name}.context"))
            }
            _ => self.context.clone(),
        };
        let stream = google_vertex::stream(&model, &context, options.as_ref(), &request);
        let events = dpi_ai::stream::collect_events(&stream)
            .await
            .iter()
            .map(|event| serde_json::to_value(event).expect("event serialises"))
            .collect();
        let result = stream.result().expect("a terminal message");
        Run {
            sent: client.sent(),
            events,
            result: serde_json::to_value(&result).expect("message serialises"),
        }
    }
}

/// A shallow merge of a scenario's model overrides into the base model.
fn merge(base: &mut Value, overrides: &Value) {
    let (Some(base), Some(overrides)) = (base.as_object_mut(), overrides.as_object()) else {
        return;
    };
    for (key, value) in overrides {
        base.insert(key.clone(), value.clone());
    }
}

fn runtime() -> Runtime {
    Runtime::new("linux", "x64", Some(("node", "v26.7.0")))
}

struct Run {
    sent: Vec<HttpRequest>,
    events: Vec<Value>,
    result: Value,
}

fn assert_request(case_name: &str, sent: &[HttpRequest], recorded: &Value) {
    if recorded.is_null() {
        assert!(
            sent.is_empty(),
            "case {case_name}: a request was sent where none was expected"
        );
        return;
    }
    assert_eq!(sent.len(), 1, "case {case_name}: request count");
    let request = &sent[0];
    assert_eq!(
        request.url,
        recorded["url"].as_str().expect("url"),
        "case {case_name}: url"
    );
    assert_eq!(
        request.method,
        recorded["method"].as_str().expect("method"),
        "case {case_name}: method"
    );
    assert_eq!(
        request.body,
        recorded["bodyText"].as_str().expect("bodyText"),
        "case {case_name}: body"
    );
    let recorded_names: Vec<&str> = recorded["headerNames"]
        .as_array()
        .expect("headerNames")
        .iter()
        .map(|name| name.as_str().expect("header name"))
        .collect();
    let names: Vec<&str> = request.headers.keys().collect();
    assert_eq!(names, recorded_names, "case {case_name}: header order");
    for name in recorded_names {
        assert_eq!(
            request.headers.get(name).map(String::as_str),
            recorded["headers"][name].as_str(),
            "case {case_name}: header {name}"
        );
    }
}

/// The scenarios whose recorded streaming `partial` this port cannot reproduce, and nothing else.
///
/// The original pushes a *reference* to one mutable `output` object into every event, and its queue
/// only copies an event when a consumer dequeues it (`utils/event-stream.ts`: `push` enqueues the
/// reference). So a recorded `text_start` carries text the turn had not accumulated yet, and a
/// recorded `text_delta` can carry the terminal stop reason. That is the original's timing, not a
/// decision of the code path this portes; matching it needs `AssistantMessageEvent.partial` to become
/// a shared cell and to be serialised on drain, which changes the streaming type for every provider
/// (`docs/PACKAGES.md`, "Known deviations").
///
/// Asserted exactly in both directions: a case that starts matching fails this list, and a case
/// outside it that stops matching fails its event comparison.
const PARTIAL_ALIASING_CASES: &[&str] = &[
    "chunked_body",
    "duplicate_tool_call_id",
    "no_finish_reason",
    "safety_finish",
    "text_only",
    "thinking_then_text",
    "tool_call_with_id",
];

/// An event without the message the original shares and mutates: `partial` for most events,
/// `error` / `message` for the terminal ones. What remains is what must always match.
fn without_shared_message(event: &Value) -> Value {
    let mut event = event.clone();
    if let Value::Object(members) = &mut event {
        members.remove("partial");
        members.remove("error");
        members.remove("message");
    }
    event
}

/// Whether the difference is only in the shared message's mutable fields: its accumulated content and
/// stop reason. Its identity fields must still match.
fn difference_is_the_shared_message(actual: &Value, recorded: &Value) -> bool {
    let (Some(actual), Some(recorded)) = (actual.as_object(), recorded.as_object()) else {
        return actual == recorded;
    };
    for key in ["type", "contentIndex", "delta", "errorMessage"] {
        if actual.get(key) != recorded.get(key) {
            return false;
        }
    }
    for key in ["partial", "error", "message"] {
        let (Some(actual_message), Some(recorded_message)) = (
            actual.get(key).and_then(Value::as_object),
            recorded.get(key).and_then(Value::as_object),
        ) else {
            if actual.get(key) != recorded.get(key) {
                return false;
            }
            continue;
        };
        for field in [
            "api",
            "provider",
            "model",
            "role",
            "timestamp",
            "responseId",
        ] {
            if actual_message.get(field) != recorded_message.get(field) {
                return false;
            }
        }
    }
    true
}

fn assert_events(case_name: &str, run: &Run, recorded: &Value) {
    let recorded_events = recorded["events"].as_array().expect("events");
    assert_eq!(
        run.events.len(),
        recorded_events.len(),
        "case {case_name}: event count"
    );

    let aliased = PARTIAL_ALIASING_CASES.contains(&case_name);
    let mut differed = false;
    for (index, (actual, expected)) in run.events.iter().zip(recorded_events).enumerate() {
        assert_eq!(
            without_shared_message(actual),
            without_shared_message(expected),
            "case {case_name}: event {index} ({}) differs outside the shared message",
            expected["type"]
        );
        if actual == expected {
            continue;
        }
        differed = true;
        assert!(
            aliased && difference_is_the_shared_message(actual, expected),
            "case {case_name}: event {index} ({}) differs in a way the aliasing does not explain:\n  actual:   {}\n  recorded: {}",
            expected["type"],
            actual,
            expected,
        );
    }
    assert_eq!(
        differed,
        aliased,
        "case {case_name}: {} the documented aliasing list, but its events {} differ",
        if aliased { "is in" } else { "is not in" },
        if differed { "do" } else { "do not" },
    );
    let result_matches = run.result == recorded["result"];
    let result_is_the_shared_message =
        difference_is_the_shared_message(&run.result, &recorded["result"]);
    assert!(
        result_matches || (aliased && result_is_the_shared_message),
        "case {case_name}: terminal message differs in a way the aliasing does not explain: {} vs {}",
        run.result,
        recorded["result"],
    );
}

/// Every scenario, in the order the suite ran them.
///
/// One test, not one per scenario, because the tool-call counter is process-global in the original: an
/// id minted in one scenario shifts the ids of the next, and running the cases in parallel or in
/// another order would compare against ids the suite never produced.
#[tokio::test(flavor = "current_thread")]
async fn every_scenario_matches_the_recorded_run() {
    let fixture = Fixture::load();
    let order = scenario_order(&fixture_text());
    assert!(!order.is_empty(), "the fixture has scenarios");
    dpi_ai::google_shared::reset_tool_call_counter();
    for name in &order {
        let case = fixture.scenario(name);
        let run = fixture.run(name, case).await;
        assert_request(name, &run.sent, &case["request"]);
        assert_events(name, &run, case);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_error_paths_carry_their_exact_messages() {
    let fixture = Fixture::load();
    for (name, expected) in [
        (
            "http_error_json",
            r#"{"error":{"code":400,"message":"bad","status":"INVALID_ARGUMENT"}}"#,
        ),
        (
            "in_stream_error",
            "got status: RESOURCE_EXHAUSTED. {\"error\":{\"code\":429,\"message\":\"quota\",\"status\":\"RESOURCE_EXHAUSTED\"}}",
        ),
        (
            "unknown_finish_reason",
            "Unhandled stop reason: SOMETHING_NEW",
        ),
        (
            "prompt_blocked",
            "Google Vertex prompt blocked: SAFETY. Safety rating: HARM_CATEGORY_HATE_SPEECH (HIGH)",
        ),
        (
            "no_finish_reason",
            "Google Vertex stream ended without a finish reason after receiving 1 chunk",
        ),
        (
            "missing_credentials",
            "Vertex AI requires a project ID. Set GOOGLE_CLOUD_PROJECT/GCLOUD_PROJECT or pass project in options.",
        ),
        (
            "missing_project",
            "Vertex AI requires a project ID. Set GOOGLE_CLOUD_PROJECT/GCLOUD_PROJECT or pass project in options.",
        ),
        (
            "missing_location",
            "Vertex AI requires a location. Set GOOGLE_CLOUD_LOCATION or pass location in options.",
        ),
        (
            "placeholder_api_key",
            "Vertex AI requires a location. Set GOOGLE_CLOUD_LOCATION or pass location in options.",
        ),
        (
            "credentials_marker",
            "Vertex AI requires a location. Set GOOGLE_CLOUD_LOCATION or pass location in options.",
        ),
        (
            "blank_api_key",
            "Could not load the default credentials. Browse to https://cloud.google.com/docs/authentication/getting-started for more information.",
        ),
    ] {
        let case = fixture.scenario(name);
        let run = fixture.run(name, case).await;
        assert_eq!(
            run.result["errorMessage"].as_str(),
            Some(expected),
            "case {name}: error message"
        );
        assert_eq!(
            run.result["stopReason"].as_str(),
            Some("error"),
            "case {name}: stop reason"
        );
    }
}

/// The credential scenarios send nothing: each one fails during resolution, before a request exists.
#[tokio::test(flavor = "current_thread")]
async fn a_credential_failure_issues_no_request() {
    let fixture = Fixture::load();
    for name in [
        "missing_credentials",
        "missing_project",
        "missing_location",
        "placeholder_api_key",
        "credentials_marker",
        "blank_api_key",
    ] {
        let case = fixture.scenario(name);
        let run = fixture.run(name, case).await;
        assert!(
            run.sent.is_empty(),
            "case {name}: a request was sent despite unresolved credentials"
        );
    }
}
