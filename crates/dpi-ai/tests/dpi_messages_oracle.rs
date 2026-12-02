// Oracle for the pi-messages adapter.
//
// `tools/suites/ai_pi_messages.mjs` runs the real `api/pi-messages.ts` against a scripted `fetch` and
// records, per scenario: the request it built (URL, method, headers, body text), the body bytes it
// was answered with, and every event and terminal message it produced. This test replays each
// scenario through the port with an `HttpClient` that returns those exact bytes in those exact
// chunks, and compares:
//
//   * **The request, byte for byte.** URL, method, header names in order, header values, and the body
//     text. This is the contract a real API sees, so it is compared as text rather than as a parsed
//     value: a key order or a `3` vs `3.0` difference is a difference.
//   * **Every event**, as JSON. A recorded event is the original's own object literal, so member
//     order is part of it.
//   * **The terminal message**, including `durationMs`, which is `0` because both sides pin the
//     stream clock.
//
// ## Why the chunks matter
//
// The recording keeps the response split at the byte offsets the scenario used, including a split
// inside a two-byte character. Feeding those chunks back means the port's SSE decoder is exercised on
// the same boundaries, so a decoder that mishandles a straddling character fails here.

use std::sync::{Arc, Mutex};

use dpi_ai::clock::{Clock, FixedClock};
use dpi_ai::dpi_messages::{self, DpiMessagesRequest};
use dpi_ai::headers::Headers;
use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai_core::{Context, DpiMessagesOptions, Model, RequestHooks, Runtime};
use serde_json::Value;
use tokio::sync::mpsc;

fn fixture() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/dpi_messages.json"
    );
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

/// The base64 of a recorded response chunk, decoded.
fn decode_base64(text: &str) -> Vec<u8> {
    // The suite only ever records UTF-8 body text, chunked at arbitrary byte offsets, so a
    // hand-rolled decoder is exact here and avoids a dependency for one call site.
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

/// A client that answers once with recorded bytes, in recorded chunks, and records the request.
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
            headers: Headers::from_pairs([("content-type", "text/event-stream")]),
            body: BodyStream::from(receiver),
        })
    }
}

/// The model, context and clock the recording used.
struct Fixture {
    data: Value,
    model: Model,
    context: Context,
    clock: Clock,
}

impl Fixture {
    fn load() -> Self {
        let data = fixture();
        let fixed = data["fixedNow"].as_f64().expect("fixedNow");
        let pinned = FixedClock::new(fixed);
        let model: Model = serde_json::from_value(data["model"].clone())
            .unwrap_or_else(|error| panic!("model: {error}"));
        let context: Context = serde_json::from_value(data["context"].clone())
            .unwrap_or_else(|error| panic!("context: {error}"));
        Self {
            data,
            model,
            context,
            clock: pinned.clock(),
        }
    }

    fn scenario(&self, name: &str) -> &Value {
        &self.data["scenarios"][name]
    }

    fn options(&self, case: &Value) -> Option<DpiMessagesOptions> {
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

    /// Runs one scenario and returns the request the port sent plus every event and the result.
    async fn run(&self, case: &Value, status: u16, status_text: &str) -> Run {
        let client = Arc::new(ScriptedClient::new(status, status_text, self.chunks(case)));
        let request = DpiMessagesRequest {
            http: client.clone(),
            clock: self.clock.clone(),
            hooks: RequestHooks::default(),
            runtime: Some(runtime()),
        };
        let options = self.options(case);
        let stream = dpi_messages::stream(&self.model, &self.context, options.as_ref(), &request);
        let events = dpi_ai::stream::collect_events(&stream)
            .await
            .iter()
            .map(|event| serde_json::to_value(event).expect("event serialises"))
            .collect();
        let result = stream.result().expect("a terminal message");
        Run {
            sent: client.sent(),
            events,
            event_types: Vec::new(),
            result: serde_json::to_value(&result).expect("message serialises"),
        }
    }
}

/// The recorded runtime, so the `User-Agent` matches. The recording was made on Node 26 on linux.
///
/// `format_user_agent` reads `dpi/<version> (<platform>; <runtime>/<version>; <arch>)`; the port's own
/// `Runtime::host()` reports no runtime, so a caller that wants the original's string supplies one.
fn runtime() -> Runtime {
    Runtime::new("linux", "x64", Some(("node", "v26.7.0")))
}

struct Run {
    sent: Vec<HttpRequest>,
    events: Vec<Value>,
    #[allow(dead_code)]
    event_types: Vec<String>,
    result: Value,
}

/// Asserts the request the port sent equals the recorded one.
fn assert_request(case_name: &str, sent: &[HttpRequest], recorded: &Value) {
    if recorded.is_null() {
        assert!(
            sent.is_empty(),
            "case {case_name}: a request was sent where the original made none"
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
    // The body is compared as text: it is what the server receives.
    assert_eq!(
        request.body,
        recorded["bodyText"].as_str().expect("bodyText"),
        "case {case_name}: body"
    );
    // Header names in wire order, then each value.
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

/// Asserts the events and the terminal message equal the recorded ones.
fn assert_events(case_name: &str, run: &Run, recorded: &Value) {
    let recorded_events = recorded["events"].as_array().expect("events");
    assert_eq!(
        run.events.len(),
        recorded_events.len(),
        "case {case_name}: event count ({} vs {})",
        run.events.len(),
        recorded_events.len()
    );
    for (index, (actual, expected)) in run.events.iter().zip(recorded_events).enumerate() {
        assert_eq!(
            actual, expected,
            "case {case_name}: event {index} ({})",
            expected["type"]
        );
    }
    assert_eq!(
        run.result, recorded["result"],
        "case {case_name}: terminal message"
    );
}

/// Runs a recorded scenario and compares the request, the events and the result.
async fn check(fixture: &Fixture, name: &str, status: u16, status_text: &str) -> Run {
    let case = fixture.scenario(name);
    let run = fixture.run(case, status, status_text).await;
    assert_request(name, &run.sent, &case["request"]);
    assert_events(name, &run, case);
    run
}

#[tokio::test(flavor = "current_thread")]
async fn text_and_tool_call() {
    let fixture = Fixture::load();
    check(&fixture, "text_and_tool_call", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn thinking_and_signatures() {
    let fixture = Fixture::load();
    check(&fixture, "thinking_and_signatures", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn full_options() {
    let fixture = Fixture::load();
    check(&fixture, "full_options", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn cache_retention_from_env() {
    let fixture = Fixture::load();
    // The recording set `env: { DPI_CACHE_RETENTION: "long" }` on the options, so the scoped value is
    // what the payload must carry. No process-environment manipulation is needed: the scoped value
    // wins, and a set variable would only matter if the scoped one were absent.
    check(&fixture, "cache_retention_from_env", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn stream_simple() {
    let fixture = Fixture::load();
    // `streamSimple` on this API only forwards the caller's fields, so the port's `stream` produces
    // the same request; the recorded one is what proves the merge adds nothing.
    check(&fixture, "stream_simple", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn wire_error_event() {
    let fixture = Fixture::load();
    check(&fixture, "wire_error_event", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn null_data_payload() {
    let fixture = Fixture::load();
    check(&fixture, "null_data_payload", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn done_sentinel() {
    let fixture = Fixture::load();
    check(&fixture, "done_sentinel", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn chunked_body() {
    let fixture = Fixture::load();
    let run = check(&fixture, "chunked_body", 200, "OK").await;
    // The response was split inside a two-byte character, so the text that survived proves the
    // decoder carried the partial sequence across the chunk boundary.
    let text = run.result["content"][0]["text"]
        .as_str()
        .expect("a text block");
    assert_eq!(text, "héllo");
}

#[tokio::test(flavor = "current_thread")]
async fn error_json_body() {
    let fixture = Fixture::load();
    check(&fixture, "error_json_body", 401, "Unauthorized").await;
}

#[tokio::test(flavor = "current_thread")]
async fn error_plain_body() {
    let fixture = Fixture::load();
    check(&fixture, "error_plain_body", 502, "Bad Gateway").await;
}

#[tokio::test(flavor = "current_thread")]
async fn error_empty_body() {
    let fixture = Fixture::load();
    check(&fixture, "error_empty_body", 500, "").await;
}

#[tokio::test(flavor = "current_thread")]
async fn missing_terminal_event() {
    let fixture = Fixture::load();
    check(&fixture, "missing_terminal_event", 200, "OK").await;
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_content_indexes() {
    let fixture = Fixture::load();
    let cases = fixture.scenario("invalid_content_indexes");
    let cases = cases.as_array().expect("a list of cases");
    assert_eq!(cases.len(), 6, "the suite recorded six guarded indexes");
    for (index, case) in cases.iter().enumerate() {
        let run = fixture.run(case, 200, "OK").await;
        assert_request(
            &format!("invalid_content_indexes[{index}]"),
            &run.sent,
            &case["request"],
        );
        assert_events(&format!("invalid_content_indexes[{index}]"), &run, case);
        assert!(
            run.result["errorMessage"]
                .as_str()
                .is_some_and(|message| message.starts_with("Invalid contentIndex")),
            "case invalid_content_indexes[{index}]: expected the index guard to fail the response"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn missing_api_key() {
    let fixture = Fixture::load();
    check(&fixture, "missing_api_key", 200, "OK").await;
}

/// The fixture's own bookkeeping is asserted too: a suite that recorded nothing would make every
/// test above pass without comparing.
#[test]
fn the_fixture_records_every_scenario() {
    let fixture = Fixture::load();
    let scenarios = fixture.data["scenarios"]
        .as_object()
        .expect("scenarios object");
    for name in [
        "text_and_tool_call",
        "thinking_and_signatures",
        "full_options",
        "cache_retention_from_env",
        "stream_simple",
        "wire_error_event",
        "null_data_payload",
        "done_sentinel",
        "chunked_body",
        "error_json_body",
        "error_plain_body",
        "error_empty_body",
        "missing_terminal_event",
        "invalid_content_indexes",
        "missing_api_key",
    ] {
        assert!(
            scenarios.contains_key(name),
            "the fixture is missing scenario {name}"
        );
    }
    // Every event recording is a list of `{type, …}` objects, so a batch of empty ones would be
    // visible here rather than as a vacuously passing comparison.
    let events = fixture.scenario("text_and_tool_call")["events"]
        .as_array()
        .expect("events");
    assert_eq!(events.len(), 10);
    assert_eq!(events[0]["type"], "start");
    assert_eq!(events[9]["type"], "done");
}
