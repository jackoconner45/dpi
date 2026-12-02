// Oracle for the Anthropic Messages adapter.
//
// `tools/suites/ai_anthropic.mjs` runs the real `api/anthropic-messages.ts` with a scripted `fetch`
// and a pinned clock, and records per scenario: every request the `@anthropic-ai/sdk` built (URL,
// sorted header list, body text), every emitted event, the terminal message, and for a path that
// sends more than once, every pass. This replays each scenario through the port and compares the
// same things.
//
// Four recorded details decide the request and are the ones to read the comments for:
//
//   * **The URL** is `baseUrl` plus `/v1/messages?beta=true`, with one trailing slash dropped when
//     both sides supply one.
//   * **The header list** is sorted, because the SDK builds a `Headers`. It is also much larger than
//     the adapter's own record: the SDK adds `accept`, its `user-agent`, `anthropic-version`, the
//     browser-access flag and the `x-stainless-*` telemetry. Those are compared too - the port
//     reproduces them from the caller's `Runtime`, which is where the original reads
//     `process.platform`/`arch`.
//   * **The body's member order is the contract.** `buildParams` assigns `model`, `messages`,
//     `max_tokens`, `stream`, and then `system`, `temperature`, `tools`, `thinking`,
//     `output_config`, `metadata`, `tool_choice` and `fallbacks`, with `thread` appended last. The
//     comparison is against the recorded body *text*, so a re-sorted body fails even when it parses
//     the same.
//   * **`betas` is not in the body.** The SDK destructures it out and sends it as `anthropic-beta`,
//     comma-joined, so a body that carries a `betas` member is wrong.
//
// The recorded `partial` is the one thing the port cannot reproduce; see `PARTIAL_ALIASING_CASES`.

use std::sync::{Arc, Mutex};

use dpi_ai::anthropic::{self, AnthropicRequest, SessionState};
use dpi_ai::clock::{Clock, FixedClock};
use dpi_ai::headers::Headers;
use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai_core::json::JsonValue;
use dpi_ai_core::{AnthropicOptions, Context, Model, RequestHooks, Runtime};
use serde_json::Value;
use tokio::sync::mpsc;

fn fixture_text() -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/anthropic.json");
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
        value = match value {
            // A recorded context list is an array, and a pointer into it is its index.
            JsonValue::Array(items) => items
                .get(
                    segment
                        .parse::<usize>()
                        .unwrap_or_else(|_| panic!("{pointer}: no {segment}")),
                )
                .unwrap_or_else(|| panic!("{pointer}: no {segment}")),
            _ => value
                .get(segment)
                .unwrap_or_else(|| panic!("{pointer}: no {segment}")),
        };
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

/// One scripted response: what the fetch call at that position answers.
struct ScriptedResponse {
    status: u16,
    status_text: String,
    chunks: Vec<Vec<u8>>,
}

struct ScriptedClient {
    responses: Vec<ScriptedResponse>,
    cursor: Mutex<usize>,
    sent: Mutex<Vec<HttpRequest>>,
}

impl ScriptedClient {
    fn new(responses: Vec<ScriptedResponse>) -> Self {
        Self {
            responses,
            cursor: Mutex::new(0),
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
        let mut cursor = self.cursor.lock().expect("not poisoned");
        let index = (*cursor).min(self.responses.len().saturating_sub(1));
        *cursor += 1;
        drop(cursor);
        let (sender, receiver) = mpsc::channel(8);
        let response = &self.responses[index];
        let status = response.status;
        let status_text = response.status_text.clone();
        let chunks = response.chunks.clone();
        tokio::spawn(async move {
            for chunk in chunks {
                if sender.send(Ok(chunk)).await.is_err() {
                    return;
                }
            }
        });
        Ok(HttpResponse {
            status,
            status_text,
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
    /// A model's `compat` is a JSON object whose member order reaches nothing in the body here, but
    /// the merged model is still built with `JsonValue`'s order so a future field cannot introduce a
    /// sorted-`Value` trap.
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
    /// object keys, and a sorted `metadata` or `headers` map is a different body.
    fn options(
        &self,
        name: &str,
        case: &Value,
        simple: bool,
        model: &Model,
    ) -> Option<AnthropicOptions> {
        if case["options"].is_null() {
            return None;
        }
        let pointer = format!("scenarios.{name}.options");
        if simple {
            let simple: dpi_ai_core::SimpleStreamOptions = ordered(&self.text, &pointer);
            let api_key = simple
                .api_key
                .clone()
                .or_else(|| Some("test-key".to_string()));
            return Some(anthropic::simple_options(model, &simple, api_key, 0.0));
        }
        Some(ordered(&self.text, &pointer))
    }

    fn pass_context(&self, name: &str, pass: usize) -> Context {
        let case = self.scenario(name);
        let contexts = case["contexts"].as_array();
        match contexts.and_then(|contexts| contexts.get(pass)) {
            Some(_) => ordered_context(&self.text, &format!("scenarios.{name}.contexts.{pass}")),
            None => match case.get("context") {
                Some(value) if !value.is_null() => {
                    ordered_context(&self.text, &format!("scenarios.{name}.context"))
                }
                _ => self.context.clone(),
            },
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

/// Runs the scenario: one stream per recorded pass, sharing the session state.
async fn run(fixture: &Fixture, name: &str, status: u16, status_text: &str) -> Run {
    let case = fixture.scenario(name);
    let model = fixture.model(name);
    let simple = case["simple"].as_bool().unwrap_or(false);
    let options = fixture.options(name, case, simple, &model);
    let sessions = SessionState::new();
    let mut sent = Vec::new();
    let mut events = Vec::new();
    let mut result = Value::Null;
    let passes = case["passes"].as_array();
    let pass_count = passes.map_or(1, Vec::len);
    for pass in 0..pass_count {
        let responses = match passes {
            Some(passes) => passes[pass]["responses"]
                .as_array()
                .expect("pass responses")
                .iter()
                .map(|response| ScriptedResponse {
                    status: response["status"]
                        .as_u64()
                        .map_or(200, |status| status as u16),
                    status_text: response["statusText"].as_str().unwrap_or("OK").to_string(),
                    chunks: response["chunks"]
                        .as_array()
                        .expect("chunks")
                        .iter()
                        .map(|chunk| decode_base64(chunk.as_str().expect("chunk")))
                        .collect(),
                })
                .collect(),
            None => vec![ScriptedResponse {
                status,
                status_text: status_text.to_string(),
                chunks: case["responseChunks"]
                    .as_array()
                    .expect("responseChunks")
                    .iter()
                    .map(|chunk| decode_base64(chunk.as_str().expect("chunk")))
                    .collect(),
            }],
        };
        let client = Arc::new(ScriptedClient::new(responses));
        let request = AnthropicRequest {
            http: client.clone(),
            clock: fixture.clock.clone(),
            hooks: RequestHooks::default(),
            runtime: Some(runtime()),
            sessions: sessions.clone(),
        };
        let context = fixture.pass_context(name, pass);
        let stream = anthropic::stream(&model, &context, options.as_ref(), &request);
        let collected = dpi_ai::stream::collect_events(&stream).await;
        sent.extend(client.sent());
        if pass + 1 == pass_count {
            events = collected
                .iter()
                .map(|event| serde_json::to_value(event).expect("event serialises"))
                .collect();
            let message = stream.result().expect("a terminal message");
            result = serde_json::to_value(&message).expect("message serialises");
        }
    }
    Run {
        sent,
        events,
        result,
    }
}

fn assert_requests(case_name: &str, sent: &[HttpRequest], recorded: &Value) {
    let recorded_requests = recorded["requests"].as_array().expect("requests");
    assert_eq!(
        sent.len(),
        recorded_requests.len(),
        "case {case_name}: request count"
    );
    for (index, recorded) in recorded_requests.iter().enumerate() {
        let request = &sent[index];
        assert_eq!(
            request.url,
            recorded["url"].as_str().expect("url"),
            "case {case_name}: request {index} url"
        );
        assert_eq!(
            request.method,
            recorded["method"].as_str().expect("method"),
            "case {case_name}: request {index} method"
        );
        assert_eq!(
            request.body,
            recorded["bodyText"].as_str().expect("bodyText"),
            "case {case_name}: request {index} body"
        );
        let recorded_names: Vec<&str> = recorded["headerNames"]
            .as_array()
            .expect("headerNames")
            .iter()
            .map(|name| name.as_str().expect("header name"))
            .collect();
        let names: Vec<&str> = request.headers.keys().collect();
        assert_eq!(
            names, recorded_names,
            "case {case_name}: request {index} header order"
        );
        for name in recorded_names {
            assert_eq!(
                request.headers.get(name).map(String::as_str),
                recorded["headers"][name].as_str(),
                "case {case_name}: request {index} header {name}"
            );
        }
    }
}

/// The scenarios whose recorded streaming `partial` this port cannot reproduce, and nothing else.
///
/// The original pushes a *reference* to one mutable `output` object into every event and its queue
/// copies only on dequeue, so a recorded `text_start` can carry text the turn had not accumulated
/// when it was pushed. Matching it needs `AssistantMessageEvent.partial` to become a shared cell
/// serialised on drain, which is a decision for the whole streaming layer (`docs/PACKAGES.md`,
/// "Known deviations").
///
/// Asserted in both directions: a case that starts matching fails this list, and a case outside it
/// that stops matching fails its event comparison.
const PARTIAL_ALIASING_CASES: &[&str] = &[];

/// The scenario whose recorded failure message carries the JSON engine's own parse error.
///
/// The original's message is `Could not parse Anthropic SSE event <name>: <V8's text>; data=…;
/// raw=…`. The engine text (`Unexpected token 'n', "{not json" is not valid JSON`) is V8's, and
/// reproducing it would mean embedding a JavaScript parser's diagnostics. The prefix and the
/// frame-dependent suffix are compared instead; nothing else in the message is rewritten.
const PARSE_ERROR_CASES: &[&str] = &["malformed_event"];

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

/// Whether two failure messages agree on everything but the JSON engine's own parse text.
///
/// The frame the message quotes (`data=…; raw=…`) is compared verbatim; only the engine's
/// description between the event name and that frame is exempt.
fn parse_error_message_matches(actual: &Value, recorded: &Value) -> bool {
    let (Some(actual), Some(recorded)) = (
        actual.get("errorMessage").and_then(Value::as_str),
        recorded.get("errorMessage").and_then(Value::as_str),
    ) else {
        return false;
    };
    let prefix = "Could not parse Anthropic SSE event ";
    let (Some(actual_frame), Some(recorded_frame)) =
        (actual.find("; data="), recorded.find("; data="))
    else {
        return false;
    };
    let header = |message: &str| message[prefix.len()..message.find(':').unwrap_or(0)].to_string();
    actual.starts_with(prefix)
        && recorded.starts_with(prefix)
        && header(actual) == header(recorded)
        && actual[actual_frame..] == recorded[recorded_frame..]
}

fn assert_events(case_name: &str, run: &Run, recorded: &Value) {
    let recorded_events = recorded["events"].as_array().expect("events");
    assert_eq!(
        run.events.len(),
        recorded_events.len(),
        "case {case_name}: event count"
    );

    let aliased = PARTIAL_ALIASING_CASES.contains(&case_name);
    // A parse failure quotes the JSON engine's own description inside the shared message, which is
    // the one difference `PARSE_ERROR_CASES` documents.
    let documented = aliased || PARSE_ERROR_CASES.contains(&case_name);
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
            documented && difference_is_the_shared_message(actual, expected),
            "case {case_name}: event {index} ({}) differs in a way the aliasing does not explain:\n  actual:   {}\n  recorded: {}",
            expected["type"],
            actual,
            expected,
        );
    }
    assert_eq!(
        differed,
        documented,
        "case {case_name}: {} the documented aliasing list, but its events {} differ",
        if documented { "is in" } else { "is not in" },
        if differed { "do" } else { "do not" },
    );
    if PARSE_ERROR_CASES.contains(&case_name) {
        assert!(
            parse_error_message_matches(&run.result, &recorded["result"]),
            "case {case_name}: the parse failure names a different event or frame: {} vs {}",
            run.result,
            recorded["result"],
        );
        let mut actual = run.result.clone();
        let mut expected = recorded["result"].clone();
        for value in [&mut actual, &mut expected] {
            if let Value::Object(members) = value {
                members.remove("errorMessage");
            }
        }
        assert_eq!(
            actual, expected,
            "case {case_name}: terminal message differs outside the parse message"
        );
        return;
    }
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
    let run = run(fixture, name, status, status_text).await;
    assert_requests(name, &run.sent, case);
    assert_events(name, &run, case);
    run
}

#[tokio::test(flavor = "current_thread")]
async fn text_and_tool_call() {
    let run = check(&Fixture::load(), "text_and_tool_call", 200, "OK").await;
    let call = &run.result["content"][1];
    assert_eq!(call["name"], "read");
    assert_eq!(call["arguments"]["path"], "a.txt");
}

#[tokio::test(flavor = "current_thread")]
async fn thinking_then_text() {
    let run = check(&Fixture::load(), "thinking_then_text", 200, "OK").await;
    assert_eq!(run.result["content"][0]["thinkingSignature"], "sig-abc");
}

#[tokio::test(flavor = "current_thread")]
async fn redacted_thinking() {
    let run = check(&Fixture::load(), "redacted_thinking", 200, "OK").await;
    assert_eq!(run.result["content"][0]["redacted"], true);
    assert_eq!(run.result["content"][0]["thinking"], "[Reasoning redacted]");
}

#[tokio::test(flavor = "current_thread")]
async fn ping_and_unknown_event() {
    check(&Fixture::load(), "ping_and_unknown_event", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn usage_cache() {
    let run = check(&Fixture::load(), "usage_cache", 200, "OK").await;
    assert_eq!(run.result["usage"]["cacheWrite1h"], 5);
    assert_eq!(run.result["usage"]["reasoning"], 6);
}

#[tokio::test(flavor = "current_thread")]
async fn full_options() {
    check(&Fixture::load(), "full_options", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn oauth() {
    let run = check(&Fixture::load(), "oauth", 200, "OK").await;
    assert_eq!(run.result["content"][0]["name"], "bash");
}

#[tokio::test(flavor = "current_thread")]
async fn copilot() {
    check(&Fixture::load(), "copilot", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn tool_declarations() {
    check(&Fixture::load(), "tool_declarations", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn strict_impossible() {
    check(&Fixture::load(), "strict_impossible", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn rich_transcript() {
    check(&Fixture::load(), "rich_transcript", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn mid_convo_tools() {
    check(&Fixture::load(), "mid_convo_tools", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn effort_markers() {
    let run = check(&Fixture::load(), "effort_markers", 200, "OK").await;
    assert_eq!(run.result["providerThinkingLevel"], "low");
}

#[tokio::test(flavor = "current_thread")]
async fn fallbacks() {
    let run = check(&Fixture::load(), "fallbacks", 200, "OK").await;
    assert_eq!(run.result["responseModel"], "claude-haiku-4-5");
}

#[tokio::test(flavor = "current_thread")]
async fn simple_thinking() {
    check(&Fixture::load(), "simple_thinking", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn simple_no_thinking() {
    check(&Fixture::load(), "simple_no_thinking", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn simple_adaptive() {
    check(&Fixture::load(), "simple_adaptive", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn trailing_slash() {
    check(&Fixture::load(), "trailing_slash", 200, "OK").await;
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
async fn error_event() {
    check(&Fixture::load(), "error_event", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn missing_message_stop() {
    let run = check(&Fixture::load(), "missing_message_stop", 200, "OK").await;
    // The partial content and the usage stay on the failed message, as the original keeps them.
    assert_eq!(run.result["content"][0]["text"], "partial");
    assert_eq!(
        run.result["errorMessage"],
        "Anthropic stream ended before message_stop"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn missing_stop_reason() {
    check(&Fixture::load(), "missing_stop_reason", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn malformed_event() {
    check(&Fixture::load(), "malformed_event", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn unknown_stop_reason() {
    check(&Fixture::load(), "unknown_stop_reason", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn refusal() {
    let run = check(&Fixture::load(), "refusal", 200, "OK").await;
    assert_eq!(run.result["errorMessage"], "policy");
}

#[tokio::test(flavor = "current_thread")]
async fn missing_api_key() {
    let run = check(&Fixture::load(), "missing_api_key", 200, "OK").await;
    assert_eq!(
        run.result["errorMessage"],
        "No API key for provider: anthropic"
    );
}

/// `streamSimple` in the original checks the key *before* it creates a stream, so it throws.
///
/// The port has no separate wrapper: `simple_options` is the mapping and `stream` is the send, so the
/// same condition surfaces as the stream's `error` event. The message is the same, which is what the
/// caller reads, and this test pins the one difference in shape.
#[tokio::test(flavor = "current_thread")]
async fn simple_missing_api_key() {
    let fixture = Fixture::load();
    let name = "simple_missing_api_key";
    let case = fixture.scenario(name);
    let model = fixture.model(name);
    let simple: dpi_ai_core::SimpleStreamOptions =
        ordered(&fixture.text, &format!("scenarios.{name}.options"));
    let options = anthropic::simple_options(&model, &simple, None, 0.0);
    let client = Arc::new(ScriptedClient::new(Vec::new()));
    let request = AnthropicRequest {
        http: client.clone(),
        clock: fixture.clock.clone(),
        hooks: RequestHooks::default(),
        runtime: Some(runtime()),
        sessions: SessionState::new(),
    };
    let context = fixture.pass_context(name, 0);
    let stream = anthropic::stream(&model, &context, Some(&options), &request);
    let events = dpi_ai::stream::collect_events(&stream).await;
    let message = stream.result().expect("a terminal message");
    assert!(client.sent().is_empty(), "no request is sent");
    assert_eq!(
        serde_json::to_value(&message).expect("serialises")["errorMessage"],
        case["thrown"]["message"],
        "the same message the original throws"
    );
    assert_eq!(
        events.last().expect("an event").type_name(),
        "error",
        "the port reports it as the stream's error event"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn openrouter() {
    let run = check(&Fixture::load(), "openrouter", 200, "OK").await;
    assert_eq!(run.result["usage"]["cost"]["total"], 0.0025);
    assert_eq!(run.result["usage"]["cost"]["totalFromProvider"], true);
}

#[tokio::test(flavor = "current_thread")]
async fn thread_continue() {
    let run = check(&Fixture::load(), "thread_continue", 200, "OK").await;
    // The second request continues the thread: no system, no tools, only the new message.
    assert_eq!(run.sent.len(), 2);
    assert!(!run.sent[1].body.contains("\"system\""));
    assert!(!run.sent[1].body.contains("\"tools\""));
    assert!(
        run.sent[1]
            .body
            .contains("\"thread\":{\"type\":\"continue\",\"previous_message_id\":\"msg_01\"}")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn strict_fallback() {
    let run = check(&Fixture::load(), "strict_fallback", 200, "OK").await;
    assert_eq!(run.sent.len(), 2);
    assert!(run.sent[0].body.contains("\"strict\":true"));
    assert!(!run.sent[1].body.contains("\"strict\":true"));
    let diagnostics = run.result["diagnostics"].as_array().expect("diagnostics");
    assert_eq!(diagnostics[0]["type"], "anthropic_strict_tools_fallback");
}

/// The fixture's bookkeeping: a suite that recorded nothing would pass every comparison above.
#[test]
fn the_fixture_records_every_scenario() {
    let fixture = Fixture::load();
    let scenarios = fixture.data["scenarios"].as_object().expect("scenarios");
    for name in [
        "text_and_tool_call",
        "thinking_then_text",
        "redacted_thinking",
        "ping_and_unknown_event",
        "usage_cache",
        "full_options",
        "oauth",
        "copilot",
        "tool_declarations",
        "strict_impossible",
        "rich_transcript",
        "mid_convo_tools",
        "effort_markers",
        "fallbacks",
        "simple_thinking",
        "simple_no_thinking",
        "simple_adaptive",
        "simple_missing_api_key",
        "trailing_slash",
        "chunked_body",
        "error_plain_body",
        "error_json_body",
        "error_empty_body",
        "error_event",
        "missing_message_stop",
        "missing_stop_reason",
        "malformed_event",
        "unknown_stop_reason",
        "refusal",
        "missing_api_key",
        "openrouter",
        "thread_continue",
        "strict_fallback",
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
