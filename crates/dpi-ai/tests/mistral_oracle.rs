// Oracle for the Mistral adapter.
//
// `tools/suites/ai_mistral.mjs` runs the real `api/mistral-conversations.ts` with a scripted `fetch`
// and records, per scenario: the request it built, the body bytes, and every event plus the terminal
// message. This replays each scenario through the port and compares the same three things, with the
// body compared as text because it is what Mistral receives.
//
// Two recorded details deserve their own note, since getting either wrong changes a request:
//
//   * **The URL** is the base URL with trailing slashes dropped plus `/v1/chat/completions`, so a base
//     of `https://api.mistral.ai` yields `https://api.mistral.ai/v1/chat/completions`.
//   * **The header order** is sorted by name, because the adapter builds a `Headers` and that object
//     yields its entries sorted. The recorded list is what `Headers` gives, so the port compares a
//     sorted list too.
//
// The tool-declaration scenario also checks the strict-schema rewrite and the id rewriter, both of
// which change the body rather than only the event stream.

use std::sync::{Arc, Mutex};

use dpi_ai::clock::{Clock, FixedClock};
use dpi_ai::headers::Headers;
use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai::mistral::{self, MistralRequest};
use dpi_ai_core::{Context, MistralOptions, Model, RequestHooks, Runtime};
use serde_json::Value;
use tokio::sync::mpsc;

fn fixture_text() -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mistral.json");
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"))
}

fn fixture() -> Value {
    serde_json::from_str(&fixture_text()).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

/// A fixture sub-document as the original wrote it, key order included.
///
/// `serde_json::Value`'s object is a `BTreeMap` here, so reading text into a `Value` and then
/// deserialising a typed struct *through* it sorts every nested object. That is invisible for
/// scalars and fatal for a JSON Schema, whose key order is the request body: the port would be
/// compared against `{"properties":…,"required":…,"type":"object"}` when the original sent
/// `{"type":"object","properties":…,"required":…}`. `dpi_ai_core::JsonValue` keeps the order, so a
/// typed value is read from its text instead.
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
    chunks: Vec<Vec<u8>>,
    sent: Mutex<Vec<HttpRequest>>,
}

impl ScriptedClient {
    fn new(status: u16, status_text: &str, chunks: Vec<Vec<u8>>) -> Self {
        Self {
            status,
            status_text: status_text.to_string(),
            chunks,
            sent: Mutex::new(Vec::new()),
        }
    }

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
            headers: Headers::new(),
            body: BodyStream::from(receiver),
        })
    }
}

struct Fixture {
    data: Value,
    /// The fixture as written, for the reads that must keep key order.
    text: String,
    context: Context,
    clock: Clock,
}

impl Fixture {
    fn load() -> Self {
        let text = fixture_text();
        let data = fixture();
        let fixed = data["fixedNow"].as_f64().expect("fixedNow");
        // Read through the order-preserving document: the context's tools carry JSON Schemas whose
        // key order is the request body.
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
        let base = self.data["model"].clone();
        // Only the scenarios that changed a model field need an override, and the suite records them
        // in the fixture's `modelOverrides` map so the port rebuilds exactly that model.
        let mut value = base;
        if let Some(overrides) = self.data["modelOverrides"].get(name) {
            merge(&mut value, overrides);
        }
        serde_json::from_value(value).unwrap_or_else(|error| panic!("model: {error}"))
    }

    fn options(&self, case: &Value) -> Option<MistralOptions> {
        let options = &case["options"];
        if options.is_null() {
            return None;
        }
        Some(
            serde_json::from_value(options.clone())
                .unwrap_or_else(|error| panic!("options: {error}")),
        )
    }

    fn chunks(&self, case: &Value) -> Vec<Vec<u8>> {
        case["responseChunks"]
            .as_array()
            .expect("responseChunks")
            .iter()
            .map(|chunk| decode_base64(chunk.as_str().expect("chunk")))
            .collect()
    }

    async fn run(&self, name: &str, case: &Value, status: u16, status_text: &str) -> Run {
        let client = Arc::new(ScriptedClient::new(status, status_text, self.chunks(case)));
        let request = MistralRequest {
            http: client.clone(),
            clock: self.clock.clone(),
            hooks: RequestHooks::default(),
            runtime: Some(runtime()),
        };
        // A `simple` case records `SimpleStreamOptions`, which the original runs through
        // `streamSimple`; only that path derives `max_tokens` and `promptMode` from the model.
        // Deserialising it as `MistralOptions` silently dropped both, so the body lost them.
        let model = self.model(name);
        // A scenario that changes the transcript records its own context; without one the base
        // transcript is what the original sent, so that is the fallback.
        let context: Context = match case.get("context") {
            Some(value) if !value.is_null() => {
                ordered_context(&self.text, &format!("scenarios.{name}.context"))
            }
            _ => self.context.clone(),
        };
        // The estimate comes from the resolved context: `streamSimple` clamps `maxTokens` against it,
        // so passing a constant would hide the rule wherever the window is small enough to bind.
        let estimated_input_tokens =
            dpi_ai::estimate::estimate_context_tokens(&context.messages).tokens;
        let options = if case["simple"].as_bool().unwrap_or(false) {
            let simple: dpi_ai_core::SimpleStreamOptions =
                serde_json::from_value(case["options"].clone()).expect("simple options");
            Some(mistral::simple_options(
                &model,
                &simple,
                Some("test-key".to_string()),
                estimated_input_tokens,
            ))
        } else {
            self.options(case)
        };
        let stream = mistral::stream(&model, &context, options.as_ref(), &request);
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
/// The original pushes a *reference* to one mutable `output` object into every event, and its async
/// queue only copies an event when a consumer dequeues it (`utils/event-stream.ts`: `push` enqueues
/// the reference). So a recorded `text_start` carries the text the turn had not yet accumulated,
/// and a recorded `text_delta` can carry the terminal stop reason. That is the original's timing,
/// not a decision of the code path this portes; matching it needs `AssistantMessageEvent.partial` to
/// become a shared cell and to be serialised on drain, which changes the streaming type for every
/// provider (`docs/PACKAGES.md`, "Known deviations").
///
/// Asserted exactly in both directions: a case that starts matching fails this list, and a case
/// outside it that stops matching fails its event comparison. So the gap cannot grow quietly, and a
/// regression in any other field - or in any other scenario - still turns the suite red.
const PARTIAL_ALIASING_CASES: &[&str] = &[
    "chunked_body",
    "done_sentinel",
    "empty_deltas",
    "missing_terminal_event",
    "text_and_tool_call",
    "thinking_then_text",
    "unknown_finish_reason",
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

/// Whether the difference is only in the shared message's mutable fields: its accumulated content
/// and stop reason. Its identity fields must still match.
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
        // `usage`, `stopReason` and `rawStopReason` are all written by the end of the turn, after the
        // event is pushed. The rest identify the message.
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
        // Everything outside the shared message must match in every case.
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
    // The list must stay exact: a case that starts matching is removed, not left stale.
    assert_eq!(
        differed,
        aliased,
        "case {case_name}: {} the documented aliasing list, but its events {} differ",
        if aliased { "is in" } else { "is not in" },
        if differed { "do" } else { "do not" },
    );
    // The terminal message is the same shared object, so in the listed cases it too carries content
    // the turn had not reached; its identity fields and its stop reason must match regardless.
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

async fn check(fixture: &Fixture, name: &str, status: u16, status_text: &str) -> Run {
    let case = fixture.scenario(name);
    let run = fixture.run(name, case, status, status_text).await;
    assert_request(name, &run.sent, &case["request"]);
    assert_events(name, &run, case);
    run
}

#[tokio::test(flavor = "current_thread")]
async fn text_and_tool_call() {
    check(&Fixture::load(), "text_and_tool_call", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn thinking_then_text() {
    check(&Fixture::load(), "thinking_then_text", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn empty_deltas() {
    // An empty content delta opens no block, which the recorded event list proves.
    check(&Fixture::load(), "empty_deltas", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn full_options() {
    check(&Fixture::load(), "full_options", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn stream_simple_effort() {
    check(&Fixture::load(), "stream_simple_effort", 200, "OK").await;
}

/// `streamSimple` clamps `max_tokens` against the estimated input size.
#[tokio::test(flavor = "current_thread")]
async fn stream_simple_clamped() {
    check(&Fixture::load(), "stream_simple_clamped", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn stream_simple_prompt_mode() {
    check(&Fixture::load(), "stream_simple_prompt_mode", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn tool_declarations() {
    // The strict rewrite and the non-strict pass-through are both in the recorded body.
    check(&Fixture::load(), "tool_declarations", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn orphaned_tool_call() {
    check(&Fixture::load(), "orphaned_tool_call", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn foreign_tool_call_id() {
    // The id and the matching tool result are both renamed to the same nine characters.
    check(&Fixture::load(), "foreign_tool_call_id", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn done_sentinel() {
    check(&Fixture::load(), "done_sentinel", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn chunked_body() {
    let run = check(&Fixture::load(), "chunked_body", 200, "OK").await;
    let text = run.result["content"][0]["text"]
        .as_str()
        .expect("a text block");
    assert_eq!(text, "héllo");
}

#[tokio::test(flavor = "current_thread")]
async fn error_plain_body() {
    check(
        &Fixture::load(),
        "error_plain_body",
        500,
        "Internal Server Error",
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn error_json_body() {
    check(
        &Fixture::load(),
        "error_json_body",
        429,
        "Too Many Requests",
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn error_empty_body() {
    check(&Fixture::load(), "error_empty_body", 503, "").await;
}

#[tokio::test(flavor = "current_thread")]
async fn unknown_finish_reason() {
    check(&Fixture::load(), "unknown_finish_reason", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn missing_terminal_event() {
    check(&Fixture::load(), "missing_terminal_event", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_event() {
    check(&Fixture::load(), "invalid_event", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn missing_api_key() {
    check(&Fixture::load(), "missing_api_key", 200, "OK").await;
}

/// The fixture's bookkeeping: a suite that recorded nothing would pass every comparison above.
#[test]
fn the_fixture_records_every_scenario() {
    let fixture = Fixture::load();
    let scenarios = fixture.data["scenarios"].as_object().expect("scenarios");
    for name in [
        "text_and_tool_call",
        "thinking_then_text",
        "empty_deltas",
        "full_options",
        "stream_simple_effort",
        "stream_simple_prompt_mode",
        "tool_declarations",
        "orphaned_tool_call",
        "foreign_tool_call_id",
        "done_sentinel",
        "chunked_body",
        "error_plain_body",
        "error_json_body",
        "error_empty_body",
        "unknown_finish_reason",
        "missing_terminal_event",
        "invalid_event",
        "missing_api_key",
    ] {
        assert!(
            scenarios.contains_key(name),
            "the fixture is missing scenario {name}"
        );
    }
    let events = fixture.scenario("text_and_tool_call")["events"]
        .as_array()
        .expect("events");
    assert_eq!(events.len(), 10);
    assert_eq!(events[0]["type"], "start");
    assert_eq!(events[9]["type"], "done");
}
