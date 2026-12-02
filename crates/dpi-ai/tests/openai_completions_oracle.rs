// Oracle for the OpenAI chat-completions adapter.
//
// `tools/suites/ai_openai_completions.mjs` runs the real `api/openai-completions.ts` with a scripted
// `fetch` and a pinned clock, and records per scenario: the request the `openai` SDK built, the body
// bytes, every event, and the terminal message. This replays each scenario through the port and
// compares the same things.
//
// Three recorded details decide the request and are therefore the ones to read the comments for:
//
//   * **The URL** is a plain concatenation: `baseUrl` plus `/chat/completions`, with one trailing
//     slash dropped when both sides supply one. `https://x/v1` and `https://x/v1/` agree;
//     `https://x/v1//` keeps both slashes.
//   * **The header list** is sorted, because the SDK builds a `Headers`. It is also *larger* than the
//     adapter's own record: the SDK adds `accept`, its `user-agent`, and the `x-stainless-*` set that
//     describes the SDK rather than the request. Those are compared too - the port reproduces them
//     from the caller's `Runtime`, which is where the original reads `process.platform`/`arch`.
//   * **The body's member order** is `buildParams`'s declaration order, with the thinking fields in
//     one slot and the sampling parameters last.
//
// The recorded `partial` is the one thing the port cannot reproduce; see `PARTIAL_ALIASING_CASES`.

use std::sync::{Arc, Mutex};

use dpi_ai::clock::{Clock, FixedClock};
use dpi_ai::headers::Headers;
use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai::openai_completions::{self, OpenAICompletionsRequest};
use dpi_ai_core::json::JsonValue;
use dpi_ai_core::{Context, Model, OpenAICompletionsOptions, RequestHooks, Runtime};
use serde_json::Value;
use tokio::sync::mpsc;

fn fixture_text() -> String {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/openai_completions.json"
    );
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"))
}

fn fixture() -> Value {
    serde_json::from_str(&fixture_text()).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

/// A fixture sub-document as the original wrote it, key order included.
///
/// `serde_json::Value`'s object is a `BTreeMap`, so reading text into a `Value` and then
/// deserialising a typed struct *through* it sorts every nested object. That is fatal for a JSON
/// Schema, whose key order is the request body, so a typed value is read from its own text instead.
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
    /// A model's `compat` carries maps whose member order reaches the request body
    /// (`chatTemplateKwargs` is the one that does), so the merged model is built with
    /// `JsonValue`'s insertion order rather than through a sorted `Value`.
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
    /// object keys, and a sorted `samplingParams` or `chatTemplateKwargs` map is a different body.
    fn options(
        &self,
        name: &str,
        case: &Value,
        simple: bool,
        model: &Model,
        estimated_input_tokens: f64,
    ) -> Option<OpenAICompletionsOptions> {
        if case["options"].is_null() {
            return None;
        }
        let pointer = format!("scenarios.{name}.options");
        if simple {
            let simple: dpi_ai_core::SimpleStreamOptions = ordered(&self.text, &pointer);
            return Some(openai_completions::simple_options(
                model,
                &simple,
                Some("test-key".to_string()),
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
        let request = OpenAICompletionsRequest {
            http: client.clone(),
            clock: self.clock.clone(),
            hooks: RequestHooks::default(),
            runtime: Some(runtime()),
        };
        let model = self.model(name);
        let simple = case["simple"].as_bool().unwrap_or(false);
        // The context is resolved first: `streamSimple` estimates its input size, and that estimate
        // clamps `maxTokens`. Measured on the original, a 10000-character transcript in an 8000-token
        // window yields `max_completion_tokens: 1046` where an estimate of 0 would yield 3904, so the
        // estimate is observable whenever the window is small enough for the clamp to bind.
        let context: Context = match case.get("context") {
            Some(value) if !value.is_null() => {
                ordered_context(&self.text, &format!("scenarios.{name}.context"))
            }
            _ => self.context.clone(),
        };
        let estimated_input_tokens =
            dpi_ai::estimate::estimate_context_tokens(&context.messages).tokens;
        let options = self.options(name, case, simple, &model, estimated_input_tokens);
        let stream = openai_completions::stream(&model, &context, options.as_ref(), &request);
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
/// The original pushes a *reference* to one mutable `output` object into every event and its queue
/// copies only on dequeue, so a recorded `text_start` carries text the turn had not accumulated yet
/// and a recorded `done`-bound event carries the terminal stop reason. Matching it needs
/// `AssistantMessageEvent.partial` to become a shared cell serialised on drain, which is a decision
/// for the whole streaming layer (`docs/PACKAGES.md`, "Known deviations").
///
/// Asserted in both directions: a case that starts matching fails this list, and a case outside it
/// that stops matching fails its event comparison.
const PARTIAL_ALIASING_CASES: &[&str] = &[
    "chunked_body",
    "error_mid_stream",
    "grammar_tool",
    "missing_finish_reason",
    "openrouter_cost",
    "parallel_tool_calls",
    "reasoning_details",
    "text_and_tool_call",
    "thinking_then_text",
];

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
async fn parallel_tool_calls() {
    // Two calls, both arguments finished, and the ids key each stream correctly.
    let run = check(&Fixture::load(), "parallel_tool_calls", 200, "OK").await;
    let calls = run.result["content"].as_array().expect("content");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["arguments"]["path"], "a");
    assert_eq!(calls[1]["arguments"]["q"], "x");
}

#[tokio::test(flavor = "current_thread")]
async fn full_options() {
    check(&Fixture::load(), "full_options", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn tool_declarations() {
    check(&Fixture::load(), "tool_declarations", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn grammar_tool() {
    // The declaration is a `custom` tool and the streamed input assembles into its one property.
    let run = check(&Fixture::load(), "grammar_tool", 200, "OK").await;
    assert_eq!(run.result["content"][0]["arguments"]["cmd"], "ls -l");
}

#[tokio::test(flavor = "current_thread")]
async fn rich_transcript() {
    check(&Fixture::load(), "rich_transcript", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn reasoning_details() {
    let run = check(&Fixture::load(), "reasoning_details", 200, "OK").await;
    let signature = run.result["content"][0]["thinkingSignature"]
        .as_str()
        .expect("a signature");
    assert!(signature.contains("\"text\":\"ab\""), "{signature}");
}

#[tokio::test(flavor = "current_thread")]
async fn usage_details() {
    check(&Fixture::load(), "usage_details", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn openrouter_cost() {
    check(&Fixture::load(), "openrouter_cost", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn openrouter_empty_stop() {
    check(&Fixture::load(), "openrouter_empty_stop", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn requires_assistant() {
    check(&Fixture::load(), "requires_assistant", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn piped_tool_call_id() {
    check(&Fixture::load(), "piped_tool_call_id", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn cache_control() {
    check(&Fixture::load(), "cache_control", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn simple_effort() {
    check(&Fixture::load(), "simple_effort", 200, "OK").await;
}

/// `streamSimple` clamps `maxTokens` against the estimated input size. A 10000-character transcript
/// in an 8000-token window produces `max_completion_tokens: 1046`; an estimate of 0 would produce
/// 3904, so this scenario fails unless the estimate is threaded through.
#[tokio::test(flavor = "current_thread")]
async fn simple_clamped() {
    check(&Fixture::load(), "simple_clamped", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn simple_off() {
    check(&Fixture::load(), "simple_off", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn deepseek_thinking() {
    check(&Fixture::load(), "deepseek_thinking", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn chat_template_thinking() {
    check(&Fixture::load(), "chat_template_thinking", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn thinking_budget() {
    check(&Fixture::load(), "thinking_budget", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn trailing_slashes() {
    check(&Fixture::load(), "trailing_slashes", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn chunked_body() {
    let run = check(&Fixture::load(), "chunked_body", 200, "OK").await;
    assert_eq!(run.result["content"][0]["text"], "héllo");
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
async fn malformed_event() {
    check(&Fixture::load(), "malformed_event", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn missing_finish_reason() {
    check(&Fixture::load(), "missing_finish_reason", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn unknown_finish_reason() {
    check(&Fixture::load(), "unknown_finish_reason", 200, "OK").await;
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
        "parallel_tool_calls",
        "full_options",
        "tool_declarations",
        "grammar_tool",
        "rich_transcript",
        "reasoning_details",
        "usage_details",
        "openrouter_cost",
        "openrouter_empty_stop",
        "requires_assistant",
        "piped_tool_call_id",
        "cache_control",
        "simple_effort",
        "simple_off",
        "deepseek_thinking",
        "chat_template_thinking",
        "thinking_budget",
        "trailing_slashes",
        "chunked_body",
        "error_plain_body",
        "error_json_body",
        "error_empty_body",
        "error_mid_stream",
        "malformed_event",
        "missing_finish_reason",
        "unknown_finish_reason",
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
