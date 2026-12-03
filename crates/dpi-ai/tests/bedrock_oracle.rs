// Oracle for the Bedrock ConverseStream adapter.
//
// `tools/suites/ai_bedrock.mjs` drives the real `api/bedrock-converse-stream.ts` through the real
// `@aws-sdk/client-bedrock-runtime`, substituting only the transport: a stub `NodeHttpHandler`
// records the `HttpRequest` the SDK built and answers with a scripted `HttpResponse`. Everything
// between the adapter and that seam is the original implementation - the command schema, the JSON
// serialiser, the endpoint resolver, the signer, the retry middleware and the event-stream decoder -
// so each scenario records:
//
//   * the request: method, protocol, host, port, path, header list in wire order, body text, and the
//     SigV4 canonical request that was signed;
//   * the response body bytes, as chunks, so a frame split across a socket read is part of the input;
//   * the events and the terminal message the adapter produced;
//   * what `onProviderStreamEvent`, `onResponse` and `onPayload` observed.
//
// The clock (`Date`) and `crypto.randomUUID` are pinned in the suite, because both reach the
// signature. That is why `authorization` can be compared byte for byte here, and why the port's
// invocation-id generator is a seam.
//
// One header is recorded but not compared: `user-agent`. The SDK's value names the JS runtime, the
// host kernel and the Node version; the port sends the crate's own identity. `x-amz-user-agent` is
// compared, and it is signed.
//
// `authorization` is compared with its signature masked. SigV4 hashes the canonical request, and
// `x-amz-user-agent` - `aws-sdk-js/<version> <name>/<version>` - is in the signed set, so the
// recorded signature is a hash over `pi/1.6.1` and the port's is a hash over `dpi/1.6.1`. No
// substitution can bridge that: a hash of one string is not a hash of another. The algorithm,
// credential scope and signed-header list are compared exactly, and the signature is required to be
// 64 lowercase hex characters; `SIGNATURE_IS_OVER_THE_IDENTITY` names the carve-out so a signature
// that starts differing for another reason still fails.
//
// The recorded `partial` is the one thing the port cannot reproduce; see `PARTIAL_ALIASING_CASES`.

use std::sync::{Arc, Mutex};

use dpi_ai::bedrock::{self, BedrockRequest, RequestIds};
use dpi_ai::clock::{Clock, FixedClock};
use dpi_ai::headers::Headers;
use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai_core::json::JsonValue;
use dpi_ai_core::{
    BedrockOptions, Context, Model, ProviderResponse, RequestHooks, Runtime, SimpleStreamOptions,
};
use serde_json::Value;
use tokio::sync::mpsc;

fn fixture_text() -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/bedrock.json");
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"))
}

fn fixture() -> Value {
    serde_json::from_str(&fixture_text()).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

/// A fixture sub-document as the original wrote it, key order included.
///
/// `serde_json::Value`'s object is a `BTreeMap`, so reading text into a `Value` and deserialising a
/// typed struct through it sorts every nested object. That is fatal for a JSON Schema, whose key order
/// is the request body, so a typed value is read from its own text instead.
fn ordered<T: serde::de::DeserializeOwned>(text: &str, pointer: &str) -> T {
    let ordered = JsonValue::parse(text).unwrap_or_else(|error| panic!("parse fixture: {error}"));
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

/// One scripted response: what the transport answers for the request at that position.
struct ScriptedResponse {
    status: u16,
    headers: Headers,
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
        let index = {
            let mut cursor = self.cursor.lock().expect("not poisoned");
            let index = (*cursor).min(self.responses.len().saturating_sub(1));
            *cursor += 1;
            index
        };
        let response = &self.responses[index];
        let status = response.status;
        let headers = response.headers.clone();
        let chunks = response.chunks.clone();
        let (sender, receiver) = mpsc::channel(8);
        tokio::spawn(async move {
            for chunk in chunks {
                if sender.send(Ok(chunk)).await.is_err() {
                    return;
                }
            }
        });
        Ok(HttpResponse {
            status,
            status_text: String::new(),
            headers,
            body: BodyStream::from(receiver),
        })
    }
}

/// The runtime the suite's `user-agent` records, so the crate's own identity is predictable.
fn runtime() -> Runtime {
    Runtime::new("linux", "x64", Some(("node", "v26.7.0")))
}

/// The `user-agent` the port sends for that runtime, which is the one header it deliberately differs on.
fn port_user_agent() -> String {
    dpi_ai_core::identity_headers::format_user_agent(None, Some(&runtime()))
}

struct Fixture {
    data: Value,
    text: String,
    clock: Clock,
}

impl Fixture {
    fn load() -> Self {
        let text = fixture_text();
        let data = fixture();
        let fixed = data["fixedNow"].as_f64().expect("fixedNow");
        Self {
            data,
            text,
            clock: FixedClock::new(fixed).clock(),
        }
    }

    fn scenario(&self, name: &str) -> &Value {
        &self.data["scenarios"][name]
    }

    fn model(&self, name: &str) -> Model {
        ordered(&self.text, &format!("scenarios.{name}.model"))
    }

    fn context(&self, name: &str) -> Context {
        ordered(&self.text, &format!("scenarios.{name}.context"))
    }

    fn options(&self, name: &str) -> Option<BedrockOptions> {
        if self.scenario(name)["options"].is_null() {
            return None;
        }
        Some(ordered(&self.text, &format!("scenarios.{name}.options")))
    }
}

/// What one scenario observed.
struct Run {
    sent: Vec<HttpRequest>,
    events: Vec<Value>,
    result: Value,
    provider_events: Vec<Value>,
    on_response: Vec<Value>,
    captured_payload: Option<Value>,
}

async fn run(fixture: &Fixture, name: &str) -> Run {
    let case = fixture.scenario(name);
    let model = fixture.model(name);
    let context = fixture.context(name);
    let responses: Vec<ScriptedResponse> = case["responses"]
        .as_array()
        .expect("responses")
        .iter()
        .map(|response| ScriptedResponse {
            status: response["status"]
                .as_u64()
                .map_or(200, |status| status as u16),
            headers: {
                let mut headers = Headers::new();
                for (header, value) in response["headers"].as_object().expect("headers") {
                    headers.set(header, value.as_str().expect("header value"));
                }
                headers
            },
            chunks: response["chunks"]
                .as_array()
                .expect("chunks")
                .iter()
                .map(|chunk| decode_base64(chunk.as_str().expect("chunk")))
                .collect(),
        })
        .collect();

    let simple = case["simple"].as_bool().unwrap_or(false);

    let hooks = case["hooks"].as_object().expect("hooks");
    let provider_events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let on_response: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));

    let recorder = Arc::clone(&provider_events);
    let response_recorder = Arc::clone(&on_response);
    let payload_recorder = Arc::clone(&captured);
    // `abort: "before"` is the scenario the suite drives with an already-cancelled signal.
    let cancel = dpi_ai_core::CancelToken::new();
    if case["abort"].as_str() == Some("before") {
        cancel.cancel();
    }
    let request_hooks = RequestHooks {
        cancel: Some(cancel),
        fetch: None,
        on_provider_stream_event: hooks["providerStreamEvent"]
            .as_bool()
            .unwrap_or(false)
            .then(|| {
                Arc::new(move |item: &dpi_ai_core::json::JsonObject| {
                    recorder
                        .lock()
                        .expect("not poisoned")
                        .push(serde_json::to_value(JsonValue::Object(item.clone())).expect("item"));
                }) as Arc<dyn Fn(&dpi_ai_core::json::JsonObject) + Send + Sync>
            }),
        on_payload: hooks["payload"].as_bool().unwrap_or(false).then(|| {
            Arc::new(move |payload: &dpi_ai_core::json::JsonObject| {
                *payload_recorder.lock().expect("not poisoned") = Some(
                    serde_json::to_value(JsonValue::Object(payload.clone())).expect("payload"),
                );
                None
            })
                as Arc<
                    dyn Fn(&dpi_ai_core::json::JsonObject) -> Option<dpi_ai_core::json::JsonObject>
                        + Send
                        + Sync,
                >
        }),
        on_response: hooks["response"].as_bool().unwrap_or(false).then(|| {
            Arc::new(move |response: &ProviderResponse| {
                response_recorder
                    .lock()
                    .expect("not poisoned")
                    .push(serde_json::to_value(response).expect("response"));
            }) as Arc<dyn Fn(&ProviderResponse) + Send + Sync>
        }),
    };

    let client = Arc::new(ScriptedClient::new(responses));
    let request = BedrockRequest {
        http: client.clone(),
        clock: fixture.clock.clone(),
        hooks: request_hooks,
        runtime: Some(runtime()),
        ids: RequestIds::fixed(&recorded_invocation_id(case)),
    };

    let options = if simple {
        let simple: SimpleStreamOptions =
            ordered(&fixture.text, &format!("scenarios.{name}.options"));
        let estimated = dpi_ai::estimate::estimate_context_tokens(&context.messages).tokens;
        Some(bedrock::simple_options(&model, &simple, estimated))
    } else {
        fixture.options(name)
    };

    let stream = bedrock::stream(&model, &context, options.as_ref(), &request);
    let events = dpi_ai::stream::collect_events(&stream).await;
    let message = stream.result().expect("a terminal message");

    Run {
        sent: client.sent(),
        events: events
            .iter()
            .map(|event| serde_json::to_value(event).expect("event serialises"))
            .collect(),
        result: serde_json::to_value(&message).expect("message serialises"),
        provider_events: provider_events.lock().expect("not poisoned").clone(),
        on_response: on_response.lock().expect("not poisoned").clone(),
        captured_payload: captured.lock().expect("not poisoned").clone(),
    }
}

/// The invocation id the suite pinned, so the port signs the same bytes.
fn recorded_invocation_id(case: &Value) -> String {
    case["requests"][0]["headers"]
        .as_array()
        .and_then(|headers| {
            headers.iter().find_map(|header| {
                let pair = header.as_array()?;
                (pair[0].as_str()? == "amz-sdk-invocation-id")
                    .then(|| pair[1].as_str().map(str::to_string))?
            })
        })
        .expect("the recorded invocation id")
}

/// The URL the recorded request went to, rebuilt from its parts.
fn recorded_url(recorded: &Value) -> String {
    let protocol = recorded["protocol"].as_str().expect("protocol");
    let host = recorded["hostname"].as_str().expect("hostname");
    let port = recorded["port"]
        .as_u64()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    let path = recorded["path"].as_str().expect("path");
    format!("{protocol}//{host}{port}{path}")
}

/// The headers the port deliberately does not reproduce, with the value it sends instead.
const DEVIATING_HEADERS: &[&str] = &["user-agent"];

/// The header whose signature cannot be compared, because the signed set includes the product name.
const SIGNATURE_IS_OVER_THE_IDENTITY: &str = "authorization";

/// The header value with the SigV4 signature replaced by `<signature>`.
fn without_signature(value: &str) -> String {
    match value.rsplit_once("Signature=") {
        Some((head, signature)) => {
            assert!(
                signature.len() == 64
                    && signature
                        .chars()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "a SigV4 signature is 64 lowercase hex characters, got {signature:?}"
            );
            format!("{head}Signature=<signature>")
        }
        None => value.to_owned(),
    }
}

fn assert_requests(case_name: &str, sent: &[HttpRequest], recorded: &Value) {
    let recorded_requests = recorded["requests"].as_array().expect("requests");
    assert_eq!(
        sent.len(),
        recorded_requests.len(),
        "case {case_name}: request count"
    );
    for (index, expected) in recorded_requests.iter().enumerate() {
        let request = &sent[index];
        assert_eq!(
            request.method,
            expected["method"].as_str().expect("method"),
            "case {case_name}: request {index} method"
        );
        assert_eq!(
            request.url,
            recorded_url(expected),
            "case {case_name}: request {index} url"
        );
        assert_eq!(
            request.body,
            expected["bodyText"].as_str().expect("bodyText"),
            "case {case_name}: request {index} body"
        );
        let recorded_headers = expected["headers"].as_array().expect("headers");
        let recorded_names: Vec<&str> = recorded_headers
            .iter()
            .map(|header| header.as_array().expect("pair")[0].as_str().expect("name"))
            .collect();
        let names: Vec<&str> = request.headers.keys().collect();
        assert_eq!(
            names, recorded_names,
            "case {case_name}: request {index} header order"
        );
        for header in recorded_headers {
            let pair = header.as_array().expect("pair");
            let name = pair[0].as_str().expect("name");
            let value = pair[1].as_str().expect("value");
            let actual = request
                .headers
                .get(name)
                .map(String::as_str)
                .unwrap_or_else(|| panic!("case {case_name}: request {index} lost {name}"));
            if DEVIATING_HEADERS.contains(&name) {
                assert_eq!(
                    actual,
                    port_user_agent(),
                    "case {case_name}: the port's {name} is not its own identity"
                );
                continue;
            }
            if name == SIGNATURE_IS_OVER_THE_IDENTITY {
                assert_eq!(
                    without_signature(actual),
                    without_signature(value),
                    "case {case_name}: request {index} header {name} (signature masked)"
                );
                continue;
            }
            assert_eq!(
                actual, value,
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
const PARTIAL_ALIASING_CASES: &[&str] = &[
    "text_stream",
    "adaptive_thinking",
    "redacted_reasoning",
    "split_frames",
    "exception_frame",
    "guardrail_stop",
    "no_stop_reason",
    "bearer_token",
    "skip_auth",
    "arn_model_id",
    "custom_endpoint",
    "rich_context",
    "response_headers",
    "simple_reasoning",
    "payload_capture",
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
        // `durationMs` is in the same class: the stream's timing writes it when the terminal event is
        // pushed, after every non-terminal event already holds this message.
        for field in ["api", "provider", "model", "role", "timestamp"] {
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
    // The terminal message is compared exactly: by the time it is pushed the turn has finished, so
    // the recorded one is its final state rather than a mid-turn snapshot.
    assert_eq!(
        run.result, recorded["result"],
        "case {case_name}: terminal message differs"
    );
}

fn assert_observers(case_name: &str, run: &Run, recorded: &Value) {
    let recorded_events = recorded["providerStreamEvents"].as_array().expect("events");
    assert_eq!(
        run.provider_events.len(),
        recorded_events.len(),
        "case {case_name}: provider stream event count"
    );
    for (index, (actual, expected)) in run.provider_events.iter().zip(recorded_events).enumerate() {
        assert_eq!(
            actual, expected,
            "case {case_name}: provider stream event {index}"
        );
    }
    assert_eq!(
        run.on_response,
        recorded["onResponseCalls"]
            .as_array()
            .expect("calls")
            .clone(),
        "case {case_name}: onResponse calls"
    );
    assert_eq!(
        run.captured_payload,
        if recorded["capturedPayload"].is_null() {
            None
        } else {
            Some(recorded["capturedPayload"].clone())
        },
        "case {case_name}: the payload onPayload observed"
    );
}

async fn check(fixture: &Fixture, name: &str) -> Run {
    let case = fixture.scenario(name);
    let run = run(fixture, name).await;
    assert_requests(name, &run.sent, case);
    assert_events(name, &run, case);
    assert_observers(name, &run, case);
    run
}

#[tokio::test(flavor = "current_thread")]
async fn text_stream() {
    let run = check(&Fixture::load(), "text_stream").await;
    assert_eq!(run.result["content"][0]["text"], "Hello");
    assert_eq!(run.result["usage"]["input"], 100);
    assert_eq!(run.result["usage"]["cacheWrite"], 40);
    assert_eq!(run.result["usage"]["cacheWrite1h"], 15);
    assert_eq!(run.result["rawStopReason"], "end_turn");
    // The pinned invocation id reaches the signed request.
    assert_eq!(
        run.sent[0]
            .headers
            .get("amz-sdk-invocation-id")
            .map(String::as_str),
        Some("11111111-2222-4333-8444-555555555555")
    );
    // The signature is over `x-amz-user-agent`, which names the product; see the module note.
    let authorization = run.sent[0].headers.get("authorization").expect("signed");
    assert_eq!(
        without_signature(authorization),
        "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20241107/us-east-1/bedrock/aws4_request, SignedHeaders=amz-sdk-invocation-id;amz-sdk-request;content-length;content-type;host;x-amz-content-sha256;x-amz-date;x-amz-security-token;x-amz-user-agent, Signature=<signature>"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn tool_use() {
    let run = check(&Fixture::load(), "tool_use").await;
    assert_eq!(run.result["content"][0]["name"], "read");
    assert_eq!(run.result["content"][0]["arguments"]["path"], "/a.txt");
    assert_eq!(run.result["stopReason"], "toolUse");
}

#[tokio::test(flavor = "current_thread")]
async fn adaptive_thinking() {
    let run = check(&Fixture::load(), "adaptive_thinking").await;
    assert_eq!(run.result["content"][0]["thinking"], "Let me think.");
    assert_eq!(run.result["content"][0]["thinkingSignature"], "sig-abc");
}

#[tokio::test(flavor = "current_thread")]
async fn redacted_reasoning() {
    let run = check(&Fixture::load(), "redacted_reasoning").await;
    assert_eq!(run.result["content"][0]["redacted"], true);
    assert_eq!(run.result["content"][0]["thinking"], "[Reasoning redacted]");
    assert_eq!(run.result["content"][0]["thinkingSignature"], "AQIDBAUG");
}

#[tokio::test(flavor = "current_thread")]
async fn split_frames() {
    // The same bytes as `text_stream`, split so a frame header, a body and a checksum each straddle a
    // chunk boundary: the decoder has to reassemble before it can decode.
    let run = check(&Fixture::load(), "split_frames").await;
    assert_eq!(run.result["content"][0]["text"], "Hello");
}

#[tokio::test(flavor = "current_thread")]
async fn exception_frame() {
    let run = check(&Fixture::load(), "exception_frame").await;
    assert_eq!(
        run.result["errorMessage"],
        "Throttling error: Too many requests, please wait."
    );
    assert_eq!(
        run.result["diagnostics"][0]["details"],
        serde_json::json!({"errorCode": "ThrottlingException"})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn error_frame() {
    let run = check(&Fixture::load(), "error_frame").await;
    // An unmodelled frame error keeps its message unprefixed: it is not a service exception.
    assert_eq!(
        run.result["errorMessage"],
        "Model stream terminated unexpectedly."
    );
    assert_eq!(
        run.result["diagnostics"][0]["details"],
        serde_json::json!({"errorCode": "ModelStreamErrorException"})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn guardrail_stop() {
    let run = check(&Fixture::load(), "guardrail_stop").await;
    assert_eq!(
        run.result["errorMessage"],
        "Provider stopped with: guardrail_intervened"
    );
    assert_eq!(run.result["rawStopReason"], "guardrail_intervened");
}

#[tokio::test(flavor = "current_thread")]
async fn no_stop_reason() {
    let run = check(&Fixture::load(), "no_stop_reason").await;
    assert_eq!(
        run.result["errorMessage"],
        "Bedrock stream ended without a stop reason"
    );
    assert_eq!(run.result["content"][0]["text"], "half");
}

#[tokio::test(flavor = "current_thread")]
async fn bearer_token() {
    let run = check(&Fixture::load(), "bearer_token").await;
    assert_eq!(
        run.sent[0].headers.get("Authorization").map(String::as_str),
        Some("Bearer bedrock-api-key")
    );
    assert_eq!(run.sent[0].headers.get("x-amz-date"), None);
    assert_eq!(run.sent[0].headers.get("authorization"), None);
}

#[tokio::test(flavor = "current_thread")]
async fn skip_auth() {
    let run = check(&Fixture::load(), "skip_auth").await;
    assert!(
        run.sent[0]
            .headers
            .get("authorization")
            .is_some_and(|value| value.contains("Credential=dummy-access-key/"))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn arn_model_id() {
    let run = check(&Fixture::load(), "arn_model_id").await;
    assert!(
        run.sent[0]
            .url
            .contains("arn%3Aaws%3Abedrock%3Aus-west-2%3A")
    );
    assert!(
        run.sent[0]
            .url
            .contains("bedrock-runtime.us-west-2.amazonaws.com")
    );
    assert!(
        run.sent[0]
            .headers
            .get("authorization")
            .is_some_and(|value| value.contains("/us-west-2/bedrock/aws4_request"))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn custom_endpoint() {
    let run = check(&Fixture::load(), "custom_endpoint").await;
    assert_eq!(
        run.sent[0].url,
        "https://gateway.example.com/bedrock//model/us.anthropic.claude-sonnet-4-5-20250929-v1%3A0/converse-stream"
    );
    assert_eq!(
        run.sent[0].headers.get("host").map(String::as_str),
        Some("gateway.example.com")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn rich_context() {
    let run = check(&Fixture::load(), "rich_context").await;
    let body = JsonValue::parse(&run.sent[0].body).expect("body");
    let messages = body
        .get("messages")
        .and_then(JsonValue::as_array)
        .expect("messages");
    assert_eq!(messages.len(), 3);
    // The error tool result's image moved after the turn's tool results, with a caption.
    let last = messages[2]
        .get("content")
        .and_then(JsonValue::as_array)
        .expect("content");
    assert_eq!(last.len(), 4);
    // The caller's `x-custom` header is in the signed set; `authorization` and `host` are not callable.
    assert_eq!(
        run.sent[0].headers.get("x-custom").map(String::as_str),
        Some("v")
    );
    assert!(
        run.sent[0]
            .headers
            .get("authorization")
            .is_some_and(|value| value.contains(";x-custom"))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn strict_tool_fallback() {
    let run = check(&Fixture::load(), "strict_tool_fallback").await;
    // The second request drops `strict` from the preferred-strict tool only.
    let second = JsonValue::parse(&run.sent[1].body).expect("body");
    let tools = second
        .get("toolConfig")
        .and_then(|config| config.get("tools"))
        .and_then(JsonValue::as_array)
        .expect("tools");
    assert!(
        tools[0]
            .get("toolSpec")
            .and_then(|spec| spec.get("strict"))
            .is_none()
    );
    assert_eq!(
        run.result["diagnostics"][0]["type"],
        "bedrock_strict_tools_fallback"
    );
    // The session remembers the rejection, as the original's module-level set does.
    assert!(
        dpi_ai::strict_tool_limits::strict_tool_limit_sessions().has_exceeded(Some("session-1"))
    );
    dpi_ai::strict_tool_limits::strict_tool_limit_sessions().cleanup_session(Some("session-1"));
}

#[tokio::test(flavor = "current_thread")]
async fn error_status() {
    let run = check(&Fixture::load(), "error_status").await;
    assert_eq!(
        run.result["errorMessage"],
        "AccessDeniedException: The security token included in the request is invalid."
    );
    assert_eq!(
        run.result["diagnostics"][0]["details"],
        serde_json::json!({
            "status": 403,
            "errorCode": "AccessDeniedException",
            "requestId": "99999999-2222-3333-4444-555555555555",
        })
    );
}

#[tokio::test(flavor = "current_thread")]
async fn response_headers() {
    check(&Fixture::load(), "response_headers").await;
}

#[tokio::test(flavor = "current_thread")]
async fn simple_reasoning() {
    let run = check(&Fixture::load(), "simple_reasoning").await;
    assert_eq!(run.result["content"][0]["thinking"], "Let me think.");
}

#[tokio::test(flavor = "current_thread")]
async fn payload_capture() {
    let run = check(&Fixture::load(), "payload_capture").await;
    assert_eq!(run.result["content"][0]["text"], "Hello");
    assert!(run.captured_payload.is_some());
}

/// A frame whose checksum does not match is rejected with the codec's own message, and the turn fails
/// instead of streaming a corrupted body: the SDK validates both checksums, so the port must too.
#[tokio::test(flavor = "current_thread")]
async fn a_corrupt_frame_fails_the_turn() {
    let fixture = Fixture::load();
    let case = fixture.scenario("text_stream");
    let mut chunks: Vec<Vec<u8>> = case["responses"][0]["chunks"]
        .as_array()
        .expect("chunks")
        .iter()
        .map(|chunk| decode_base64(chunk.as_str().expect("chunk")))
        .collect();
    // Flip one body byte of the first frame: the prelude checksum still matches, the message one does
    // not.
    chunks[0][16] ^= 0x01;
    let client = Arc::new(ScriptedClient::new(vec![ScriptedResponse {
        status: 200,
        headers: Headers::new(),
        chunks,
    }]));
    let request = BedrockRequest {
        http: client,
        clock: fixture.clock.clone(),
        hooks: RequestHooks::default(),
        runtime: Some(runtime()),
        ids: RequestIds::fixed("11111111-2222-4333-8444-555555555555"),
    };
    let options = fixture.options("text_stream");
    let stream = bedrock::stream(
        &fixture.model("text_stream"),
        &fixture.context("text_stream"),
        options.as_ref(),
        &request,
    );
    let _ = dpi_ai::stream::collect_events(&stream).await;
    let message = stream.result().expect("a terminal message");
    assert_eq!(message.stop_reason, dpi_ai_core::StopReason::Error);
    let error = message.error_message.expect("an error message");
    assert!(
        error.starts_with("The message checksum ("),
        "unexpected message: {error}"
    );
}
