// Oracle for the OpenAI Responses adapter.
//
// `tools/suites/ai_openai_responses.mjs` runs the real `api/openai-responses.ts` with a scripted
// `fetch` and a pinned clock, and records per scenario: the request the `openai` SDK built, the
// body bytes, every event, and the terminal message. This replays each scenario through the port
// and compares the same things.
//
// Three recorded details decide the request and are therefore the ones to read the comments for:
//
//   * **The URL** is a plain concatenation: `baseUrl` plus `/responses`, with one trailing slash
//     dropped when both sides supply one. `https://x/v1` and `https://x/v1/` agree;
//     `https://x/v1//` keeps both slashes.
//   * **The header list** is sorted, because the SDK builds a `Headers`. It is also *larger* than
//     the adapter's own record: the SDK adds `accept`, its `user-agent` and the `x-stainless-*` set
//     that describes the SDK. Those are compared too: the port reproduces them from the caller's
//     `Runtime`, which is where the original reads `process.platform`/`arch`/`version`.
//   * **The body's member order** is `buildParams`'s declaration order, with the sampling
//     parameters appended last. `serde_json`'s map sorts, so the body is compared as *text*.
//
// The recorded `partial` is the one thing the port may not reproduce; see
// `PARTIAL_ALIASING_CASES`.

use std::sync::{Arc, Mutex};

use dpi_ai::clock::{Clock, FixedClock};
use dpi_ai::headers::Headers;
use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai::openai_responses::{self, OpenAIResponsesRequest};
use dpi_ai_core::json::JsonValue;
use dpi_ai_core::{Context, Model, OpenAIResponsesOptions, RequestHooks, Runtime};
use serde_json::Value;
use tokio::sync::mpsc;

fn fixture_text() -> String {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/openai_responses.json"
    );
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"))
}

fn fixture() -> Value {
    serde_json::from_str(&fixture_text()).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

/// A fixture sub-document as the original wrote it, key order included.
///
/// `serde_json::Value`'s object is a `BTreeMap`, so reading text into a `Value` and then
/// deserialising a typed struct *through* it sorts every nested object. That is fatal for a tool's
/// JSON Schema and for `samplingParams`, whose key order reaches the body, so a typed value is read
/// from its own text instead.
fn ordered<T: serde::de::DeserializeOwned>(text: &str, pointer: &str) -> T {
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

fn ordered_context(text: &str, pointer: &str) -> Context {
    ordered(text, pointer)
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

    /// The model a scenario ran with, read from the order-preserving document.
    ///
    /// A model's `thinkingLevelMap` and `samplingParams` reach the request body, so the merged model
    /// is built with `JsonValue`'s insertion order rather than through a sorted `Value`.
    fn model(&self, name: &str) -> Model {
        let ordered = dpi_ai_core::json::JsonValue::parse(&self.text)
            .unwrap_or_else(|error| panic!("parse fixture: {error}"));
        let mut merged = ordered
            .get("model")
            .and_then(JsonValue::as_object)
            .cloned()
            .expect("model");
        if let Some(JsonValue::Object(overrides)) = ordered
            .get("modelOverrides")
            .and_then(|overrides| overrides.get(name))
        {
            for (key, value) in overrides.iter() {
                merged.insert(key, value.clone());
            }
        }
        let document = JsonValue::Object(merged).to_json_text();
        serde_json::from_str(&document).unwrap_or_else(|error| panic!("model: {error}"))
    }

    /// The options a scenario ran with.
    ///
    /// Read from the order-preserving document, never through a `Value`: a `Value` round trip sorts
    /// object keys, and a sorted `samplingParams` map is a different body.
    fn options(
        &self,
        name: &str,
        case: &Value,
        simple: bool,
        model: &Model,
        estimated_input_tokens: f64,
    ) -> Option<OpenAIResponsesOptions> {
        if case["options"].is_null() {
            return None;
        }
        let pointer = format!("scenarios.{name}.options");
        if simple {
            let simple: dpi_ai_core::SimpleStreamOptions = ordered(&self.text, &pointer);
            return Some(openai_responses::simple_options(
                model,
                &simple,
                simple.api_key.clone(),
                estimated_input_tokens,
            ));
        }
        Some(ordered(&self.text, &pointer))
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
        let observed_responses: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let observer = observed_responses.clone();
        let hooks = RequestHooks {
            on_response: Some(Arc::new(move |response: &dpi_ai_core::ProviderResponse| {
                observer
                    .lock()
                    .expect("not poisoned")
                    .push(serde_json::to_value(response).expect("response serialises"));
            })),
            ..RequestHooks::default()
        };
        let request = OpenAIResponsesRequest {
            http: client.clone(),
            clock: self.clock.clone(),
            hooks,
            runtime: Some(runtime()),
            wire: dpi_ai::openai_responses::WireProfile::default(),
        };
        let model = self.model(name);
        let simple = case["simple"].as_bool().unwrap_or(false);
        let context: Context = match case.get("context") {
            Some(value) if !value.is_null() => {
                ordered_context(&self.text, &format!("scenarios.{name}.context"))
            }
            _ => self.context.clone(),
        };
        // The estimate comes from the resolved context: `streamSimple` clamps `maxTokens` against it.
        let estimated_input_tokens =
            dpi_ai::estimate::estimate_context_tokens(&context.messages).tokens;
        let options = self.options(name, case, simple, &model, estimated_input_tokens);
        let stream = openai_responses::stream(&model, &context, options.as_ref(), &request);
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
            responses: observed_responses.lock().expect("not poisoned").clone(),
        }
    }
}

fn runtime() -> Runtime {
    Runtime::new("linux", "x64", Some(("node", "v26.7.0")))
}

struct Run {
    sent: Vec<HttpRequest>,
    events: Vec<Value>,
    result: Value,
    responses: Vec<Value>,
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
/// The original pushes a *reference* to one mutable `output` object into every event and its queue
/// copies only on dequeue, so a recorded `*_delta` can carry text a later delta added. Matching it
/// needs `AssistantMessageEvent.partial` to become a shared cell serialised on drain, which is a
/// decision for the whole streaming layer (`docs/PACKAGES.md`, "Known deviations").
///
/// Asserted in both directions: a case that starts matching fails this list, and a case outside it
/// that stops matching fails its event comparison.
const PARTIAL_ALIASING_CASES: &[&str] = &[];

fn without_shared_message(event: &Value) -> Value {
    let mut event = event.clone();
    if let Value::Object(members) = &mut event {
        members.remove("partial");
        members.remove("error");
        members.remove("message");
    }
    event
}

/// Whether the difference is only in the shared message's mutable fields.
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
        // `durationMs` is in the same class: the stream's timing writes it when the terminal event
        // is pushed, after every non-terminal event already holds this message.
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

fn assert_responses(case_name: &str, run: &Run, recorded: &Value) {
    let expected = recorded["responses"].as_array().expect("responses");
    if expected.is_empty() {
        return;
    }
    assert_eq!(
        run.responses.len(),
        expected.len(),
        "case {case_name}: observed response count"
    );
    for (actual, expected) in run.responses.iter().zip(expected) {
        assert_eq!(
            actual["status"], expected["status"],
            "case {case_name}: response status"
        );
    }
}

async fn check(fixture: &Fixture, name: &str, status: u16, status_text: &str) -> Run {
    let case = fixture.scenario(name);
    let run = fixture.run(name, case, status, status_text).await;
    assert_request(name, &run.sent, &case["request"]);
    assert_events(name, &run, case);
    assert_responses(name, &run, case);
    run
}

#[tokio::test(flavor = "current_thread")]
async fn text_and_tool_call() {
    check(&Fixture::load(), "text_and_tool_call", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn observed_response() {
    check(&Fixture::load(), "observed_response", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn reasoning_text() {
    check(&Fixture::load(), "reasoning_text", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn refusal() {
    check(&Fixture::load(), "refusal", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn grammar_tool() {
    // The declaration is a `custom` tool and the streamed input assembles into its one property.
    let run = check(&Fixture::load(), "grammar_tool", 200, "OK").await;
    assert_eq!(run.result["content"][0]["arguments"]["cmd"], "ls -l");
}

#[tokio::test(flavor = "current_thread")]
async fn full_options() {
    check(&Fixture::load(), "full_options", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn chatgpt_sign_in() {
    check(&Fixture::load(), "chatgpt_sign_in", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn configuration_update() {
    let run = check(&Fixture::load(), "configuration_update", 200, "OK").await;
    assert_eq!(run.result["providerThinkingLevel"], "low");
}

#[tokio::test(flavor = "current_thread")]
async fn tool_declarations() {
    check(&Fixture::load(), "tool_declarations", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn rich_transcript() {
    check(&Fixture::load(), "rich_transcript", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn incomplete_length() {
    let run = check(&Fixture::load(), "incomplete_length", 200, "OK").await;
    assert_eq!(run.result["stopReason"], "length");
    assert_eq!(run.result["rawStopReason"], "incomplete.max_output_tokens");
}

#[tokio::test(flavor = "current_thread")]
async fn incomplete_content_filter() {
    let run = check(&Fixture::load(), "incomplete_content_filter", 200, "OK").await;
    assert_eq!(run.result["stopReason"], "error");
    assert_eq!(
        run.result["errorMessage"],
        "Response incomplete: content_filter"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn final_answer_phase() {
    check(&Fixture::load(), "final_answer_phase", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn encrypted_backfill() {
    let run = check(&Fixture::load(), "encrypted_backfill", 200, "OK").await;
    let signature = run.result["content"][0]["thinkingSignature"]
        .as_str()
        .expect("a signature");
    assert!(signature.contains("enc_az"), "{signature}");
}

#[tokio::test(flavor = "current_thread")]
async fn reasoning_removals() {
    let run = check(&Fixture::load(), "reasoning_removals", 200, "OK").await;
    assert_eq!(
        run.result["diagnostics"][0]["type"],
        "openai_input_transformations"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn usage_and_tier() {
    check(&Fixture::load(), "usage_and_tier", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn simple_effort() {
    check(&Fixture::load(), "simple_effort", 200, "OK").await;
}

/// `streamSimple` clamps `maxOutputTokens` against the estimated input size.
#[tokio::test(flavor = "current_thread")]
async fn simple_clamped() {
    check(&Fixture::load(), "simple_clamped", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn simple_off() {
    check(&Fixture::load(), "simple_off", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn trailing_slashes() {
    check(&Fixture::load(), "trailing_slashes", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn chunked_body() {
    let run = check(&Fixture::load(), "chunked_body", 200, "OK").await;
    assert_eq!(run.result["content"][0]["text"], "h\u{e9}llo");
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
async fn error_mid_stream() {
    check(&Fixture::load(), "error_mid_stream", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn response_failed() {
    check(&Fixture::load(), "response_failed", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn no_terminal_event() {
    check(&Fixture::load(), "no_terminal_event", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn unfinished_tool_call() {
    check(&Fixture::load(), "unfinished_tool_call", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn malformed_event() {
    check(&Fixture::load(), "malformed_event", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn cache_none_explicit() {
    check(&Fixture::load(), "cache_none_explicit", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn cache_long_explicit() {
    check(&Fixture::load(), "cache_long_explicit", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn cache_long_legacy() {
    check(&Fixture::load(), "cache_long_legacy", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn cache_long_unsupported() {
    check(&Fixture::load(), "cache_long_unsupported", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn min_output_tokens() {
    check(&Fixture::load(), "min_output_tokens", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn max_output_tokens_unsupported() {
    check(&Fixture::load(), "max_output_tokens_unsupported", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn preset_choice_and_model_sampling() {
    check(
        &Fixture::load(),
        "preset_choice_and_model_sampling",
        200,
        "OK",
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn xai_include() {
    check(&Fixture::load(), "xai_include", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn additional_tools() {
    check(&Fixture::load(), "additional_tools", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn tool_search() {
    check(&Fixture::load(), "tool_search", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn namespaced_call() {
    let run = check(&Fixture::load(), "namespaced_call", 200, "OK").await;
    assert_eq!(run.result["content"][0]["namespace"], "fs");
}

#[tokio::test(flavor = "current_thread")]
async fn empty_assistant_dropped() {
    check(&Fixture::load(), "empty_assistant_dropped", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn missing_api_key() {
    let run = check(&Fixture::load(), "missing_api_key", 200, "OK").await;
    assert_eq!(
        run.result["errorMessage"],
        "No API key for provider: openai"
    );
}

/// The fixture's bookkeeping: a suite that recorded nothing would pass every comparison above.
#[test]
fn the_fixture_records_every_scenario() {
    let fixture = Fixture::load();
    let scenarios = fixture.data["scenarios"].as_object().expect("scenarios");
    for name in [
        "text_and_tool_call",
        "observed_response",
        "reasoning_text",
        "refusal",
        "grammar_tool",
        "full_options",
        "chatgpt_sign_in",
        "configuration_update",
        "tool_declarations",
        "rich_transcript",
        "incomplete_length",
        "incomplete_content_filter",
        "final_answer_phase",
        "encrypted_backfill",
        "reasoning_removals",
        "usage_and_tier",
        "simple_effort",
        "simple_off",
        "trailing_slashes",
        "chunked_body",
        "error_plain_body",
        "error_json_body",
        "error_empty_body",
        "error_mid_stream",
        "response_failed",
        "no_terminal_event",
        "unfinished_tool_call",
        "malformed_event",
        "cache_none_explicit",
        "cache_long_explicit",
        "cache_long_legacy",
        "cache_long_unsupported",
        "min_output_tokens",
        "max_output_tokens_unsupported",
        "preset_choice_and_model_sampling",
        "xai_include",
        "additional_tools",
        "tool_search",
        "namespaced_call",
        "empty_assistant_dropped",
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
    assert_eq!(events.len(), 14);
    assert_eq!(events[0]["type"], "start");
    assert_eq!(events[13]["type"], "done");
}
