// The OAuth flows against the oracle recorded from the original TypeScript.
//
// `tools/suites/ai_oauth.mjs` imports `packages/ai/src/auth/oauth/*.ts` and records, for every flow,
// the requests it made (URL, method, headers in the flow's order, body), the events it reported, the
// prompts it asked, the poll timings under a fake clock, the credential it stored, and the messages
// of its failures. This test drives the port with the same scripted inputs and compares.
//
// Regenerate the fixture with:
//
//   node tools/suites/ai_oauth.mjs > crates/dpi-ai/tests/fixtures/oauth.json
//
// The expected values are only ever read from the fixture; nothing here is hand-written. The inputs
// the suite patched are reproduced as builders: `scripted_random` returns the byte fills the suite's
// `crypto.getRandomValues` returned (byte `i` of draw `n` is `n * 0x11 + i`), and
// `advancing_clock` moves a `FixedClock` forward by each sleep so a poll sequence lands on the
// recorded milliseconds.
//
// Three things cannot be reproduced byte for byte and are compared after normalization, each stated
// at its assertion: a `node:crypto` `randomBytes` state/nonce, an ephemeral callback port, and the
// V8 `stack=` segment of a wrapped error message.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use dpi_ai::auth::{
    AuthEvent, AuthInteraction, AuthPrompt, LoginOptions, ModelsError, OAuthAuth, OAuthToken,
    Signal,
};
use dpi_ai::clock::FixedClock;
use dpi_ai::http::{HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai::oauth::anthropic::AnthropicOAuth;
use dpi_ai::oauth::callback_server::{
    CallbackOrManual, CallbackServerStartError, OAuthCallbackServerOptions,
    start_oauth_callback_server, wait_for_callback_or_manual_input,
};
use dpi_ai::oauth::device_code::{
    DeviceCodePoll, DeviceCodePollOptions, DeviceCodePollResult, poll_oauth_device_code_flow,
};
use dpi_ai::oauth::github_copilot::GitHubCopilotOAuth;
use dpi_ai::oauth::kimi_coding::KimiCodingOAuth;
use dpi_ai::oauth::meta::MetaOAuth;
use dpi_ai::oauth::openai_chatgpt::OpenAIChatGPTOAuth;
use dpi_ai::oauth::openai_codex::OpenAICodexOAuth;
use dpi_ai::oauth::openrouter::OpenRouterOAuth;
use dpi_ai::oauth::pkce::generate_pkce;
use dpi_ai::oauth::radius::RadiusOAuth;
use dpi_ai::oauth::runtime::{
    EmptyOAuthEnv, FixedOAuthEnv, OAuthContext, OAuthRandom, ScriptedRandom,
};
use dpi_ai::oauth::trusted_url::trusted_http_url;
use dpi_ai::oauth::xai::XaiOAuth;
use dpi_ai::retry::Sleeper;
use dpi_ai_core::CancelToken;
use serde_json::Value;

/// Gives the callback server's accept task a turn, so a server that was just closed has released the
/// fixed port before the next case binds it. The library closes asynchronously (the accept task drops
/// the listener when it observes the close), and this runtime is single-threaded.
async fn release_port() {
    tokio::time::sleep(Duration::from_millis(20)).await;
}

/// The flows that use the fixed port 1455 - Codex's browser callback and ChatGPT's callback server -
/// cannot run concurrently in one process, so they take this lock for the length of a test.
static PORT_1455: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The suite's patched `crypto.randomUUID` value.
const ZERO_UUID: &str = "11111111-2222-4333-8444-555555555555";
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The suite's clock origin, `2026-03-09T00:00:00Z`.
const START_MS: f64 = 1_773_014_400_000.0;

fn fixture() -> Value {
    let text = include_str!("fixtures/oauth.json");
    serde_json::from_str(text).expect("the recorded fixture parses")
}

fn at<'a>(value: &'a Value, path: &[&str]) -> &'a Value {
    let mut current = value;
    for key in path {
        current = current
            .get(*key)
            .unwrap_or_else(|| panic!("the fixture has {}", path.join(".")));
    }
    current
}

fn text_at(value: &Value, path: &[&str]) -> String {
    at(value, path)
        .as_str()
        .unwrap_or_else(|| panic!("{} is a string", path.join(".")))
        .to_string()
}

fn optional_text(value: &Value, path: &[&str]) -> Option<String> {
    at(value, path).as_str().map(str::to_string)
}

/// A scripted `addEventListener`-free random source: the fills and UUIDs the suite patched in.
fn scripted_random(draws: &[u8], uuids: &[&str]) -> Arc<ScriptedRandom> {
    let fills = draws
        .iter()
        .map(|draw| (0..32u16).map(|index| draw * 0x11 + index as u8).collect())
        .collect();
    Arc::new(ScriptedRandom::new(
        fills,
        uuids.iter().map(|uuid| (*uuid).to_string()).collect(),
    ))
}

/// The one-byte fill a PKCE verifier for `draw` produces.
fn fill_for(draw: u8) -> Vec<u8> {
    (0..32u16).map(|index| draw * 0x11 + index as u8).collect()
}

/// A sleeper that moves a pinned clock forward, which is what the suite's fake timers did.
struct AdvancingSleeper {
    clock: FixedClock,
    slept: Mutex<Vec<f64>>,
}

impl AdvancingSleeper {
    fn new(clock: FixedClock) -> Arc<Self> {
        Arc::new(Self {
            clock,
            slept: Mutex::new(Vec::new()),
        })
    }

    /// The clock readings after each wait, which are the fixture's `timings`.
    fn delays(&self) -> Vec<f64> {
        self.slept.lock().expect("not poisoned").clone()
    }
}

#[async_trait]
impl Sleeper for AdvancingSleeper {
    async fn sleep(&self, delay_ms: f64, cancel: Option<&CancelToken>) -> Result<(), ()> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(());
        }
        // The fixture records the fake clock's reading when each timer fired, which is the clock
        // after the wait, not the wait itself.
        self.clock.set(self.clock_value() + delay_ms);
        self.slept
            .lock()
            .expect("not poisoned")
            .push(self.clock_value() - START_MS);
        Ok(())
    }
}

impl AdvancingSleeper {
    fn clock_value(&self) -> f64 {
        self.clock.clock().now_ms()
    }
}

/// One scripted answer.
#[derive(Clone)]
struct Answer {
    status: u16,
    status_text: String,
    body: String,
}

impl Answer {
    fn json(body: &Value) -> Self {
        Self {
            status: 200,
            status_text: String::new(),
            body: body.to_string(),
        }
    }
}

/// A scripted `fetch`: answers in order and records every request the flow made.
struct ScriptedHttp {
    answers: Mutex<VecDeque<Answer>>,
    requests: Mutex<Vec<HttpRequest>>,
}

impl ScriptedHttp {
    fn new(answers: Vec<Answer>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into()),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().expect("not poisoned").clone()
    }
}

#[async_trait]
impl HttpClient for ScriptedHttp {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.requests
            .lock()
            .expect("not poisoned")
            .push(request.clone());
        let answer = self
            .answers
            .lock()
            .expect("not poisoned")
            .pop_front()
            .unwrap_or(Answer {
                status: 599,
                status_text: "no scripted answer".to_string(),
                body: String::new(),
            });
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let _ = sender.send(Ok(answer.body.into_bytes())).await;
        Ok(HttpResponse {
            status: answer.status,
            status_text: answer.status_text,
            headers: dpi_ai::headers::Headers::new(),
            body: receiver,
        })
    }
}

/// The HTTP status text a client with no status line reports, used where the flow prints it.
fn status_text(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "",
    }
}

fn answer(status: u16, body: &str) -> Answer {
    Answer {
        status,
        status_text: status_text(status).to_string(),
        body: body.to_string(),
    }
}

/// The interaction the suite scripted: answers in order, records prompts and events.
struct ScriptedInteraction {
    answers: Mutex<VecDeque<AnswerFn>>,
    prompts: Mutex<Vec<AuthPrompt>>,
    events: Mutex<Vec<AuthEvent>>,
}

type AnswerFn = Box<dyn Fn(&AuthPrompt) -> Result<String, ModelsError> + Send + Sync>;

impl ScriptedInteraction {
    fn new(answers: Vec<AnswerFn>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into()),
            prompts: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
        })
    }

    /// A constant answer, for a flow whose prompt is one question.
    fn answering(answer: &str) -> Arc<Self> {
        let answer = answer.to_string();
        Self::new(vec![Box::new(move |_| Ok(answer.clone()))])
    }

    fn prompts(&self) -> Vec<AuthPrompt> {
        self.prompts.lock().expect("not poisoned").clone()
    }

    fn events(&self) -> Vec<AuthEvent> {
        self.events.lock().expect("not poisoned").clone()
    }

    fn auth_url(&self) -> Option<String> {
        self.events().into_iter().find_map(|event| match event {
            AuthEvent::AuthUrl { url, .. } => Some(url),
            _ => None,
        })
    }
}

#[async_trait]
impl AuthInteraction for ScriptedInteraction {
    async fn prompt(&self, prompt: &AuthPrompt) -> Result<String, ModelsError> {
        self.prompts
            .lock()
            .expect("not poisoned")
            .push(prompt.clone());
        let answer = self
            .answers
            .lock()
            .expect("not poisoned")
            .pop_front()
            .ok_or_else(|| {
                ModelsError::new(dpi_ai::auth::ModelsErrorCode::Oauth, "unexpected prompt")
            })?;
        answer(prompt)
    }

    fn notify(&self, event: AuthEvent) {
        self.events.lock().expect("not poisoned").push(event);
    }
}

/// The context every flow uses: the pinned clock, the advancing sleeper and scripted randomness.
fn context(
    http: Arc<dyn HttpClient>,
    clock: &FixedClock,
    sleeper: &Arc<AdvancingSleeper>,
    random: Arc<dyn OAuthRandom>,
) -> OAuthContext {
    OAuthContext::new(http)
        .with_clock(clock.clock())
        .with_sleeper(sleeper.clone())
        .with_random(random)
        .with_env(Arc::new(EmptyOAuthEnv))
}

/// Asserts the requests the port made equal the fixture's, field for field.
fn assert_requests(recorded: &[HttpRequest], expected: &Value) {
    let expected = expected.as_array().expect("requests are an array");
    assert_eq!(
        recorded.len(),
        expected.len(),
        "request count: {:?}",
        recorded
            .iter()
            .map(|request| &request.url)
            .collect::<Vec<_>>()
    );
    for (index, (recorded, expected)) in recorded.iter().zip(expected).enumerate() {
        assert_eq!(
            recorded.url,
            text_at(expected, &["url"]),
            "request {index} url"
        );
        assert_eq!(
            recorded.method,
            text_at(expected, &["method"]),
            "request {index} method"
        );
        let headers: Vec<(String, String)> = recorded
            .headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.clone()))
            .collect();
        let expected_headers: Vec<(String, String)> = expected["headers"]
            .as_array()
            .expect("headers are an array")
            .iter()
            .map(|pair| {
                (
                    pair[0].as_str().expect("a name").to_string(),
                    pair[1].as_str().expect("a value").to_string(),
                )
            })
            .collect();
        assert_eq!(headers, expected_headers, "request {index} headers");
        match expected["body"].as_str() {
            Some(body) => assert_eq!(recorded.body, body, "request {index} body"),
            None => assert_eq!(recorded.body, "", "request {index} has no body"),
        }
    }
}

/// Asserts a credential equals the fixture's `{type, access, refresh, expires, extras}`.
fn assert_credential(token: &OAuthToken, expected: &Value) {
    assert_eq!(text_at(expected, &["type"]), "oauth");
    assert_eq!(token.access, text_at(expected, &["access"]), "access");
    assert_eq!(token.refresh, text_at(expected, &["refresh"]), "refresh");
    let expires = at(expected, &["expires"])
        .as_f64()
        .expect("expires is a number");
    assert_eq!(token.expires.get(), expires, "expires");
    let extras = at(expected, &["extras"])
        .as_object()
        .expect("extras is an object");
    assert_eq!(
        token.extra.iter().count(),
        extras.len(),
        "extras: {:?}",
        token.extra.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    for (name, value) in extras {
        assert_eq!(
            token.extra.get(name),
            Some(&json_value(value)),
            "extra {name}"
        );
    }
}

/// A `serde_json` value as the crate's JSON value, for comparing extras.
fn json_value(value: &Value) -> dpi_ai_core::json::JsonValue {
    dpi_ai_core::json::JsonValue::parse(&value.to_string()).expect("a JSON value")
}

/// The prompt the fixture recorded, as `(type, message, placeholder-or-options)`.
fn prompt_shape(prompt: &AuthPrompt) -> Value {
    match prompt {
        AuthPrompt::Text {
            message,
            placeholder,
        } => serde_json::json!({
            "type": "text", "message": message, "placeholder": placeholder,
        }),
        AuthPrompt::Secret {
            message,
            placeholder,
        } => serde_json::json!({
            "type": "secret", "message": message, "placeholder": placeholder,
        }),
        AuthPrompt::ManualCode {
            message,
            placeholder,
        } => serde_json::json!({
            "type": "manual_code", "message": message, "placeholder": placeholder,
        }),
        AuthPrompt::Select { message, options } => serde_json::json!({
            "type": "select",
            "message": message,
            "options": options.iter().map(|option| serde_json::json!({
                "id": option.id, "label": option.label,
            })).collect::<Vec<_>>(),
        }),
    }
}

/// Asserts the prompts the port asked equal the fixture's, ignoring fields the fixture omits.
fn assert_prompts(prompts: &[AuthPrompt], expected: &Value) {
    let expected = expected.as_array().expect("prompts are an array");
    assert_eq!(prompts.len(), expected.len(), "prompt count");
    for (prompt, expected) in prompts.iter().zip(expected) {
        let shape = prompt_shape(prompt);
        for key in ["type", "message"] {
            assert_eq!(shape[key], expected[key], "prompt {key}");
        }
        if let Some(placeholder) = expected.get("placeholder").and_then(Value::as_str) {
            assert_eq!(shape["placeholder"], placeholder, "prompt placeholder");
        }
        if let Some(options) = expected.get("options").and_then(Value::as_array) {
            let actual = shape["options"].as_array().expect("options");
            assert_eq!(actual.len(), options.len(), "option count");
            for (option, expected) in actual.iter().zip(options) {
                assert_eq!(option["id"], expected["id"]);
                assert_eq!(option["label"], expected["label"]);
            }
        }
    }
}

/// Asserts the `device_code` events the port reported equal the fixture's, without its `type` field.
fn assert_device_events(events: &[AuthEvent], expected: &Value) {
    let expected = expected
        .as_array()
        .expect("events are an array")
        .iter()
        .filter(|event| event.get("userCode").is_some())
        .cloned()
        .collect::<Vec<Value>>();
    let actual: Vec<&AuthEvent> = events
        .iter()
        .filter(|event| matches!(event, AuthEvent::DeviceCode { .. }))
        .collect();
    assert_eq!(actual.len(), expected.len(), "device_code event count");
    for (event, expected) in actual.into_iter().zip(expected) {
        let AuthEvent::DeviceCode {
            user_code,
            verification_uri,
            interval_seconds,
            expires_in_seconds,
            ..
        } = event
        else {
            unreachable!("filtered above")
        };
        assert_eq!(user_code, &text_at(&expected, &["userCode"]));
        assert_eq!(verification_uri, &text_at(&expected, &["verificationUri"]));
        assert_eq!(
            interval_seconds.map(dpi_ai_core::JsNumber::get),
            expected["intervalSeconds"].as_f64(),
            "interval"
        );
        assert_eq!(
            expires_in_seconds.map(dpi_ai_core::JsNumber::get),
            expected["expiresInSeconds"].as_f64(),
            "expires_in"
        );
    }
}

/// Asserts the progress messages the port reported, in order.
fn assert_progress(events: &[AuthEvent], expected: &[String]) {
    let actual: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            AuthEvent::Progress { message } => Some(message.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(&actual, expected);
}

/// A nested string, or `None` when the path or the value is absent.
fn nested_text(value: &Value, path: &[&str]) -> Option<String> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_str().map(str::to_string)
}

fn error_message(error: &ModelsError) -> String {
    error.message.clone()
}

// ---------------------------------------------------------------------------------------------
// The core modules
// ---------------------------------------------------------------------------------------------

#[test]
fn the_pkce_verifier_and_challenge_match_the_original() {
    let fixture = fixture();
    for draw in at(&fixture, &["pkce", "draws"]).as_array().expect("draws") {
        let index = u8::try_from(draw["draw"].as_u64().expect("a draw index")).expect("small");
        let random = ScriptedRandom::new(vec![fill_for(index)], Vec::new());
        let pkce = generate_pkce(&random);
        assert_eq!(pkce.verifier, text_at(draw, &["verifier"]));
        assert_eq!(pkce.challenge, text_at(draw, &["challenge"]));
    }
    // RFC 7636's pair, which `pkce.rs`'s unit test also pins against the recorded digest.
    let rfc = at(&fixture, &["pkce", "rfc"]);
    assert_eq!(text_at(rfc, &["verifier"]).len(), 43);
    assert_eq!(text_at(rfc, &["challenge"]).len(), 43);
}

#[test]
fn a_trusted_url_is_normalized_or_refused() {
    let fixture = fixture();
    for case in at(&fixture, &["trustedUrl"]).as_array().expect("cases") {
        let input = text_at(case, &["input"]);
        let expected = optional_text(case, &["expected"]);
        assert_eq!(trusted_http_url(&input), expected, "input {input:?}");
    }
}

/// The poller the device-code section runs: the fixture's results, timed by the pinned clock.
struct ScriptedPoll {
    results: Mutex<VecDeque<DeviceCodePollResult<String>>>,
    polls: Mutex<Vec<f64>>,
    clock: FixedClock,
}

#[async_trait]
impl DeviceCodePoll<String> for ScriptedPoll {
    async fn poll(&self) -> DeviceCodePollResult<String> {
        self.polls
            .lock()
            .expect("not poisoned")
            .push(self.clock.clock().now_ms() - START_MS);
        self.results
            .lock()
            .expect("not poisoned")
            .pop_front()
            .unwrap_or(DeviceCodePollResult::Failed {
                message: "unexpected extra poll".to_string(),
            })
    }
}

#[tokio::test]
async fn the_device_code_poller_matches_the_original() {
    let fixture = fixture();
    for script in at(&fixture, &["deviceCode"]).as_array().expect("scripts") {
        let name = text_at(script, &["name"]);
        if script.get("cancelled").and_then(Value::as_bool) == Some(true) {
            // A cancelled flow: the poll aborts its own token and the following sleep reports it.
            let cancel = CancelToken::new();
            let clock = FixedClock::new(START_MS);
            let sleeper = AdvancingSleeper::new(clock.clone());
            let poll = ScriptedPoll {
                results: Mutex::new(VecDeque::from([DeviceCodePollResult::Pending])),
                polls: Mutex::new(Vec::new()),
                clock: clock.clone(),
            };
            let context = OAuthContext::new(no_http())
                .with_clock(clock.clock())
                .with_sleeper(sleeper.clone())
                .with_cancel(cancel.clone());
            let poll = CancelAfterFirstPoll {
                inner: poll,
                cancel,
            };
            let result = poll_oauth_device_code_flow(
                DeviceCodePollOptions {
                    interval_seconds: Some(5.0),
                    expires_in_seconds: Some(30.0),
                    wait_before_first_poll: false,
                },
                &poll,
                &context,
                &Signal::default(),
            )
            .await;
            assert_eq!(
                result.err().map(|error| error.message),
                Some(text_at(script, &["expected", "error"])),
                "{name}"
            );
            continue;
        }
        let results: Vec<DeviceCodePollResult<String>> = script["results"]
            .as_array()
            .map(|results| {
                results
                    .iter()
                    .map(
                        |result| match result["status"].as_str().expect("a status") {
                            "pending" => DeviceCodePollResult::Pending,
                            "slow_down" => DeviceCodePollResult::SlowDown {
                                interval_seconds: result["intervalSeconds"].as_f64(),
                            },
                            "failed" => DeviceCodePollResult::Failed {
                                message: text_at(result, &["message"]),
                            },
                            "complete" => {
                                DeviceCodePollResult::Complete(text_at(result, &["value"]))
                            }
                            other => panic!("unknown status {other}"),
                        },
                    )
                    .collect()
            })
            .unwrap_or_default();
        let clock = FixedClock::new(START_MS);
        let sleeper = AdvancingSleeper::new(clock.clone());
        let poll = ScriptedPoll {
            results: Mutex::new(results.into()),
            polls: Mutex::new(Vec::new()),
            clock: clock.clone(),
        };
        let context = OAuthContext::new(no_http())
            .with_clock(clock.clock())
            .with_sleeper(sleeper.clone());
        let result = poll_oauth_device_code_flow(
            DeviceCodePollOptions {
                interval_seconds: script["intervalSeconds"].as_f64(),
                expires_in_seconds: script["expiresInSeconds"].as_f64(),
                wait_before_first_poll: script["waitBeforeFirstPoll"].as_bool().unwrap_or(false),
            },
            &poll,
            &context,
            &Signal::default(),
        )
        .await;
        match script["expected"].get("value") {
            Some(value) => assert_eq!(
                result.expect("the flow completes").as_str(),
                value.as_str().expect("a value"),
                "{name}"
            ),
            None => assert_eq!(
                result.err().map(|error| error.message),
                Some(text_at(script, &["expected", "error"])),
                "{name}"
            ),
        }
        let polls: Vec<f64> = poll.polls.lock().expect("not poisoned").clone();
        assert_eq!(polls, timings(script, "polls"), "{name} poll times");
        assert_eq!(
            sleeper.delays(),
            timings(script, "timings"),
            "{name} sleeps"
        );
    }
}

/// The `cancelled` script: the poll cancels the context's token, so the following sleep rejects.
struct CancelAfterFirstPoll {
    inner: ScriptedPoll,
    cancel: CancelToken,
}

#[async_trait]
impl DeviceCodePoll<String> for CancelAfterFirstPoll {
    async fn poll(&self) -> DeviceCodePollResult<String> {
        let result = self.inner.poll().await;
        self.cancel.cancel();
        result
    }
}

fn timings(script: &Value, name: &str) -> Vec<f64> {
    script[name]
        .as_array()
        .expect("timings are an array")
        .iter()
        .map(|value| value.as_f64().expect("a number"))
        .collect()
}

/// A one-shot raw HTTP exchange against a loopback address, returning the response parts.
async fn raw_exchange(
    port: u16,
    request_line: &str,
    method: &str,
) -> (u16, Vec<(String, String)>, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("the callback server accepts");
    let request =
        format!("{method} {request_line} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("the request is written");
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .await
        .expect("the response arrives");
    let raw = String::from_utf8(raw).expect("the response is text");
    let (head, body) = raw.split_once("\r\n\r\n").expect("a response head");
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|status| status.parse().ok())
        .expect("a status line");
    let headers = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.to_string(), value.trim().to_string()))
        })
        .collect();
    (status, headers, body.to_string())
}

/// The port of the fixture's `portOf`: the redirect URI's port.
fn port_of(redirect_uri: &str) -> u16 {
    url_port(redirect_uri)
}

fn url_port(uri: &str) -> u16 {
    uri.rsplit(':')
        .next()
        .and_then(|tail| tail.split('/').next())
        .and_then(|port| port.parse().ok())
        .expect("a port")
}

/// A client that answers nothing: the sections that never make a request.
fn no_http() -> Arc<dyn HttpClient> {
    ScriptedHttp::new(Vec::new())
}

/// An interaction whose prompt never settles, as a real UI prompt is while the browser is open.
struct PendingInteraction;

#[async_trait]
impl AuthInteraction for PendingInteraction {
    async fn prompt(&self, _prompt: &AuthPrompt) -> Result<String, ModelsError> {
        std::future::pending().await
    }

    fn notify(&self, _event: AuthEvent) {}
}

/// The fixture's failure message, whichever nesting the section recorded it under.
fn fixture_error(value: &Value) -> String {
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        return error.to_string();
    }
    if let Some(error) = value
        .get("expected")
        .and_then(|expected| expected.get("error"))
        .and_then(Value::as_str)
    {
        return error.to_string();
    }
    if let Some(error) = value
        .get("result")
        .and_then(|result| result.get("error"))
        .and_then(Value::as_str)
    {
        return error.to_string();
    }
    for path in [
        vec!["value", "result", "error"],
        vec!["expected", "value", "result", "error"],
    ] {
        let mut current = value;
        let mut found = true;
        for key in &path {
            match current.get(*key) {
                Some(next) => current = next,
                None => {
                    found = false;
                    break;
                }
            }
        }
        if found && let Some(error) = current.as_str() {
            return error.to_string();
        }
    }
    panic!("no recorded error in {value}");
}

// ---------------------------------------------------------------------------------------------
// The callback server
// ---------------------------------------------------------------------------------------------

/// The completion every callback-server case starts from.
fn completing(options: OAuthCallbackServerOptions<String>) -> OAuthCallbackServerOptions<String> {
    options
}

fn echo_completion()
-> Arc<dyn Fn(String) -> dpi_ai::oauth::callback_server::CallbackCompletion<String> + Send + Sync> {
    Arc::new(|code: String| Box::pin(async move { Ok(format!("completed:{code}")) }))
}

#[tokio::test]
async fn the_callback_server_answers_like_the_original() {
    let fixture = fixture();
    let recorded = at(&fixture, &["callbackServer"]);
    let clock = FixedClock::new(START_MS);
    let context = OAuthContext::new(no_http()).with_clock(clock.clock());

    // The redirect URI: the bind host or the redirect host, with the bound port.
    for expected in recorded["redirectUris"].as_array().expect("redirect URIs") {
        let redirect_host = expected["options"]["redirectHost"]
            .as_str()
            .map(str::to_string);
        let host = text_at(expected, &["options", "host"]);
        let server = start_oauth_callback_server(
            completing(OAuthCallbackServerOptions {
                provider_name: "Example".to_string(),
                host,
                port: 0,
                path: "/callback".to_string(),
                redirect_host,
                state: Some("expected-state".to_string()),
                complete: echo_completion(),
                timeout_ms: None,
            }),
            &context,
        )
        .await
        .expect("the server binds");
        let uri = url::Url::parse(&server.redirect_uri()).expect("a URL");
        assert_eq!(format!("{}:", uri.scheme()), text_at(expected, &["scheme"]));
        // The fixture records the URL's host exactly as `new URL` prints it: an IPv6 literal keeps its
        // brackets, a name or IPv4 address has none.
        let recorded_host = text_at(expected, &["host"]);
        // `Url::host_str` renders an IPv6 literal with its brackets already.
        assert_eq!(uri.host_str().expect("a host"), recorded_host, "host");
        assert_eq!(uri.path(), text_at(expected, &["path"]));
        server.close();
    }

    for expected in recorded["waits"].as_array().expect("waits") {
        let name = text_at(expected, &["name"]);
        let request = expected["request"].as_str();
        let redirect_host = expected["name"] == "noState";
        let server = start_oauth_callback_server(
            completing(OAuthCallbackServerOptions {
                provider_name: "Example".to_string(),
                host: "127.0.0.1".to_string(),
                port: 0,
                path: "/callback".to_string(),
                redirect_host: None,
                state: (!redirect_host).then(|| "expected-state".to_string()),
                complete: match name.as_str() {
                    "completionFailure" => Arc::new(|_code: String| {
                        Box::pin(async {
                            Err(ModelsError::new(
                                dpi_ai::auth::ModelsErrorCode::Oauth,
                                "token exchange failed",
                            ))
                        })
                    }),
                    _ => echo_completion(),
                },
                timeout_ms: None,
            }),
            &context,
        )
        .await
        .expect("the server binds");
        let port = port_of(&server.redirect_uri());
        // A request case: the response bytes, then how the wait settled.
        if let Some(request) = request {
            let method = expected["method"].as_str().unwrap_or("GET");
            let (status, headers, body) = raw_exchange(port, request, method).await;
            assert_eq!(
                status,
                expected["response"]["status"].as_u64().expect("a status") as u16,
                "{name} status"
            );
            assert_eq!(
                body,
                text_at(&expected["response"], &["body"]),
                "{name} body"
            );
            let recorded_headers: Vec<(String, String)> = expected["response"]["headers"]
                .as_array()
                .expect("headers")
                .iter()
                .map(|pair| {
                    (
                        pair[0].as_str().expect("a name").to_string(),
                        pair[1].as_str().expect("a value").to_string(),
                    )
                })
                .collect();
            let content_type = recorded_headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                .map(|(_, value)| value.clone());
            let cache_control = recorded_headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("cache-control"))
                .map(|(_, value)| value.clone());
            assert_eq!(
                headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                    .map(|(_, value)| value.clone()),
                content_type,
                "{name} content-type"
            );
            assert_eq!(
                headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("cache-control"))
                    .map(|(_, value)| value.clone()),
                cache_control,
                "{name} cache-control"
            );
            assert_eq!(
                headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, value)| value.parse::<usize>().ok()),
                Some(body.len()),
                "{name} content-length"
            );
            if let Some(settled) = expected.get("settled") {
                if settled.get("stillWaiting").and_then(Value::as_bool) == Some(true) {
                    let pending =
                        tokio::time::timeout(Duration::from_millis(50), server.wait(None)).await;
                    assert!(pending.is_err(), "{name} still waits");
                    server.cancel();
                } else if let Some(value) = settled.get("value") {
                    let outcome = server.wait(None).await.expect("the wait settles");
                    match value.as_str() {
                        Some(value) => assert_eq!(outcome.as_deref(), Some(value), "{name} value"),
                        None => assert_eq!(outcome, None, "{name} value"),
                    }
                } else if let Some(error) = settled.get("error").and_then(Value::as_str) {
                    let outcome = server.wait(None).await.expect_err("the wait rejects");
                    assert_eq!(error_message(&outcome), error, "{name} error");
                }
            }
        }
        server.close();
    }

    // A second callback while the first is completing is a conflict.
    {
        let (sender, receiver) = tokio::sync::oneshot::channel::<String>();
        let receiver = Mutex::new(Some(receiver));
        let server = start_oauth_callback_server(
            OAuthCallbackServerOptions {
                provider_name: "Example".to_string(),
                host: "127.0.0.1".to_string(),
                port: 0,
                path: "/callback".to_string(),
                redirect_host: None,
                state: Some("expected-state".to_string()),
                complete: Arc::new(move |_code: String| {
                    let receiver = receiver.lock().expect("not poisoned").take();
                    Box::pin(async move {
                        match receiver {
                            Some(receiver) => receiver.await.map_err(|_| {
                                ModelsError::new(dpi_ai::auth::ModelsErrorCode::Oauth, "dropped")
                            }),
                            None => Ok("done".to_string()),
                        }
                    })
                }),
                timeout_ms: None,
            },
            &context,
        )
        .await
        .expect("the server binds");
        let port = port_of(&server.redirect_uri());
        let first = tokio::spawn(async move {
            raw_exchange(port, "/callback?code=c&state=expected-state", "GET").await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let second = raw_exchange(port, "/callback?code=c&state=expected-state", "GET").await;
        let expected = recorded["waits"]
            .as_array()
            .expect("waits")
            .iter()
            .find(|case| case["name"] == "secondCallback")
            .expect("the second-callback case");
        assert_eq!(
            second.0,
            expected["second"]["status"].as_u64().expect("a status") as u16
        );
        assert_eq!(second.2, text_at(&expected["second"], &["body"]));
        server.cancel();
        // The claimed completion still finishes.
        let _ = sender.send("done".to_string());
        let first = first.await.expect("the first request completes");
        assert_eq!(
            first.0,
            expected["first"]["status"].as_u64().expect("a status") as u16
        );
        assert_eq!(
            server.wait(None).await.expect("the wait settles"),
            Some("done".to_string())
        );
        server.close();
    }

    // Cancelled before a callback: the wait resolves with nothing and a later request conflicts.
    {
        let server = start_oauth_callback_server(
            OAuthCallbackServerOptions {
                provider_name: "Example".to_string(),
                host: "127.0.0.1".to_string(),
                port: 0,
                path: "/callback".to_string(),
                redirect_host: None,
                state: Some("expected-state".to_string()),
                complete: echo_completion(),
                timeout_ms: None,
            },
            &context,
        )
        .await
        .expect("the server binds");
        server.cancel();
        assert_eq!(server.wait(None).await.expect("the wait settles"), None);
        let expected = recorded["waits"]
            .as_array()
            .expect("waits")
            .iter()
            .find(|case| case["name"] == "cancelled")
            .expect("the cancelled case");
        let late = raw_exchange(
            port_of(&server.redirect_uri()),
            "/callback?code=c&state=expected-state",
            "GET",
        )
        .await;
        assert_eq!(
            late.0,
            expected["response"]["status"].as_u64().expect("a status") as u16
        );
        server.close();
    }

    // Aborted, timed out, already aborted, closed, and a port already taken.
    for (name, timeout_ms, cancel, close_first) in [
        ("aborted", None, true, false),
        ("timeout", Some(10), false, false),
        ("closed", None, false, true),
    ] {
        let expected = recorded["waits"]
            .as_array()
            .expect("waits")
            .iter()
            .find(|case| case["name"] == name)
            .expect("the case");
        let token = CancelToken::new();
        let options = OAuthCallbackServerOptions {
            provider_name: "Example".to_string(),
            host: "127.0.0.1".to_string(),
            port: 0,
            path: "/callback".to_string(),
            redirect_host: None,
            state: Some("expected-state".to_string()),
            complete: echo_completion(),
            timeout_ms,
        };
        let mut context = OAuthContext::new(no_http()).with_clock(clock.clock());
        if cancel {
            context = context.with_cancel(token.clone());
        }
        let server = start_oauth_callback_server(options, &context)
            .await
            .expect("the server binds");
        if cancel {
            token.cancel();
        }
        if close_first {
            server.close();
        }
        let error = server
            .wait(if cancel { Some(&token) } else { None })
            .await
            .expect_err("the wait rejects");
        assert_eq!(
            error_message(&error),
            text_at(expected, &["settled", "error"]),
            "{name}"
        );
        server.close();
    }
    {
        let token = CancelToken::new();
        token.cancel();
        let context = OAuthContext::new(no_http()).with_cancel(token);
        let error = match start_oauth_callback_server(
            OAuthCallbackServerOptions {
                provider_name: "Example".to_string(),
                host: "127.0.0.1".to_string(),
                port: 0,
                path: "/callback".to_string(),
                redirect_host: None,
                state: None,
                complete: echo_completion(),
                timeout_ms: None,
            },
            &context,
        )
        .await
        {
            Ok(_) => panic!("an aborted start fails"),
            Err(error) => error,
        };
        let expected = recorded["waits"]
            .as_array()
            .expect("waits")
            .iter()
            .find(|case| case["name"] == "alreadyAborted")
            .expect("the case");
        assert_eq!(error.to_string(), text_at(&expected["settled"], &["error"]));
    }
    {
        // The port is taken, which the flows treat as a distinguishable failure.
        let blocker = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a free port");
        let port = blocker.local_addr().expect("an address").port();
        let error = match start_oauth_callback_server(
            OAuthCallbackServerOptions {
                provider_name: "Example".to_string(),
                host: "127.0.0.1".to_string(),
                port,
                path: "/callback".to_string(),
                redirect_host: None,
                state: None,
                complete: echo_completion(),
                timeout_ms: None,
            },
            &context,
        )
        .await
        {
            Ok(_) => panic!("the taken port fails"),
            Err(error) => error,
        };
        assert_eq!(error, CallbackServerStartError::AddressInUse);
    }

    // `waitForCallbackOrManualInput`: the callback wins, the pasted input wins, and a failure.
    let manual = at(&fixture, &["callbackServer", "manual"]);
    {
        let server = start_oauth_callback_server(
            OAuthCallbackServerOptions {
                provider_name: "Example".to_string(),
                host: "127.0.0.1".to_string(),
                port: 0,
                path: "/callback".to_string(),
                redirect_host: None,
                state: Some("expected-state".to_string()),
                complete: echo_completion(),
                timeout_ms: None,
            },
            &context,
        )
        .await
        .expect("the server binds");
        let port = port_of(&server.redirect_uri());
        let pending = tokio::spawn(async move {
            raw_exchange(
                port,
                "/callback?code=from-browser&state=expected-state",
                "GET",
            )
            .await
        });
        let interaction = PendingInteraction;
        let result = wait_for_callback_or_manual_input(
            &interaction,
            Some(&server),
            "paste",
            server.redirect_uri(),
            None,
        )
        .await
        .expect("the callback wins");
        assert_eq!(
            result,
            CallbackOrManual::Callback(text_at(&manual[0], &["expected", "value"]))
        );
        pending.await.expect("the request completes");
        server.close();
    }
    {
        let server = start_oauth_callback_server(
            OAuthCallbackServerOptions {
                provider_name: "Example".to_string(),
                host: "127.0.0.1".to_string(),
                port: 0,
                path: "/callback".to_string(),
                redirect_host: None,
                state: Some("expected-state".to_string()),
                complete: echo_completion(),
                timeout_ms: None,
            },
            &context,
        )
        .await
        .expect("the server binds");
        let interaction = ScriptedInteraction::answering("pasted");
        let result = wait_for_callback_or_manual_input(
            interaction.as_ref(),
            Some(&server),
            "paste",
            server.redirect_uri(),
            None,
        )
        .await
        .expect("the prompt wins");
        assert_eq!(
            result,
            CallbackOrManual::Manual(text_at(&manual[1], &["expected", "input"]))
        );
        server.close();
    }
    {
        let interaction = ScriptedInteraction::answering("pasted");
        let result = wait_for_callback_or_manual_input::<String>(
            interaction.as_ref(),
            None,
            "paste",
            "http://localhost/callback".to_string(),
            None,
        )
        .await
        .expect("the prompt is the only path");
        assert_eq!(
            result,
            CallbackOrManual::Manual(text_at(&manual[2], &["expected", "input"]))
        );
    }
    {
        let server = start_oauth_callback_server(
            OAuthCallbackServerOptions {
                provider_name: "Example".to_string(),
                host: "127.0.0.1".to_string(),
                port: 0,
                path: "/callback".to_string(),
                redirect_host: None,
                state: Some("expected-state".to_string()),
                complete: echo_completion(),
                timeout_ms: None,
            },
            &context,
        )
        .await
        .expect("the server binds");
        let interaction = ScriptedInteraction::new(vec![Box::new(|_| {
            Err(ModelsError::new(
                dpi_ai::auth::ModelsErrorCode::Oauth,
                "prompt cancelled",
            ))
        })]);
        let error = wait_for_callback_or_manual_input(
            interaction.as_ref(),
            Some(&server),
            "paste",
            server.redirect_uri(),
            None,
        )
        .await
        .expect_err("the prompt's failure propagates");
        assert_eq!(
            error_message(&error),
            text_at(&manual[3], &["expected", "error"])
        );
        server.close();
    }
}

// ---------------------------------------------------------------------------------------------
// Anthropic: the authorization-code provider
// ---------------------------------------------------------------------------------------------

const TOKEN_ANSWER: &str =
    r#"{"access_token":"access-token","refresh_token":"refresh-token","expires_in":3600}"#;

fn token_json(access: &str, refresh: &str, expires_in: u32) -> Answer {
    Answer::json(&serde_json::json!({
        "access_token": access,
        "refresh_token": refresh,
        "expires_in": expires_in,
    }))
}

/// The PKCE verifier a scripted draw produces, which is the state the flow sends.
fn verifier_for(draw: u8) -> String {
    generate_pkce(&ScriptedRandom::new(vec![fill_for(draw)], Vec::new())).verifier
}

/// The PKCE challenge a scripted draw produces.
fn challenge_for(draw: u8) -> String {
    generate_pkce(&ScriptedRandom::new(vec![fill_for(draw)], Vec::new())).challenge
}

#[tokio::test]
async fn the_anthropic_flow_matches_the_original() {
    let fixture = fixture();
    let section = at(&fixture, &["anthropic"]);
    let copy_code = at(section, &["copyCode"]);
    let clock = FixedClock::new(START_MS);
    let sleeper = AdvancingSleeper::new(clock.clone());

    // The copy-code method: the whole exchange is deterministic.
    {
        let http = ScriptedHttp::new(vec![Answer::json(
            &serde_json::from_str::<Value>(TOKEN_ANSWER).expect("the token answer"),
        )]);
        let context = context(
            http.clone(),
            &clock,
            &sleeper,
            scripted_random(&[0], &[ZERO_UUID]),
        );
        let flow = AnthropicOAuth::new(context);
        let verifier = verifier_for(0);
        let interaction = ScriptedInteraction::new(vec![
            Box::new(|_| Ok("copy_code".to_string())),
            Box::new(move |_| Ok(format!("copied-code#{verifier}"))),
        ]);
        let token = flow
            .login(interaction.as_ref(), None)
            .await
            .expect("the login completes");
        assert_eq!(
            interaction.auth_url().expect("an authorization URL"),
            text_at(copy_code, &["authUrl"])
        );
        assert_eq!(
            interaction
                .events()
                .into_iter()
                .find_map(|event| match event {
                    AuthEvent::AuthUrl { instructions, .. } => instructions,
                    _ => None,
                })
                .expect("instructions"),
            text_at(copy_code, &["instructions"])
        );
        assert_progress(
            &interaction.events(),
            &at(copy_code, &["progress"])
                .as_array()
                .expect("progress")
                .iter()
                .map(|message| message.as_str().expect("a message").to_string())
                .collect::<Vec<String>>(),
        );
        assert_prompts(&interaction.prompts(), at(copy_code, &["prompts"]));
        assert_requests(&http.requests(), at(copy_code, &["requests"]));
        assert_credential(&token, at(copy_code, &["expected"]));
        assert_eq!(flow.name(), text_at(section, &["name"]));
        assert!(flow.is_subscription());
        assert_eq!(
            flow.login_label(),
            optional_text(section, &["loginLabel"]).as_deref()
        );
        // `toAuth` is derived from the access token, which the fixture recorded for a synthetic
        // credential.
        let auth = flow
            .to_auth(&OAuthToken {
                access: "token".to_string(),
                refresh: "r".to_string(),
                expires: dpi_ai_core::JsNumber::new(0.0),
                extra: dpi_ai_core::Extra::new(),
            })
            .await
            .expect("toAuth");
        assert_eq!(
            auth.api_key.as_deref(),
            optional_text(section, &["toAuth", "apiKey"]).as_deref()
        );
    }

    // The browser method with the preferred port taken: the redirect URI is ephemeral, so the URL
    // and the exchange body are compared with the port normalized as `<port>`.
    {
        let blocker = std::net::TcpListener::bind(("127.0.0.1", 53692)).ok();
        let http = ScriptedHttp::new(vec![Answer::json(
            &serde_json::from_str::<Value>(TOKEN_ANSWER).expect("the token answer"),
        )]);
        let context = context(
            http.clone(),
            &clock,
            &sleeper,
            scripted_random(&[1], &[ZERO_UUID]),
        );
        let flow = AnthropicOAuth::new(context);
        let verifier = verifier_for(1);
        let interaction = ScriptedInteraction::new(vec![
            Box::new(|_| Ok("browser".to_string())),
            Box::new(move |prompt| match prompt {
                AuthPrompt::ManualCode { placeholder, .. } => Ok(format!(
                    "{}?code=browser-code&state={verifier}",
                    placeholder.as_deref().unwrap_or_default()
                )),
                other => Err(ModelsError::new(
                    dpi_ai::auth::ModelsErrorCode::Oauth,
                    format!("unexpected prompt {other:?}"),
                )),
            }),
        ]);
        let token = flow
            .login(interaction.as_ref(), None)
            .await
            .expect("the login completes");
        drop(blocker);
        let expected = at(section, &["browser"]);
        let auth_url = interaction.auth_url().expect("an authorization URL");
        // The callback port is ephemeral; the fixture replaces the digits with `<port>`.
        let port = ephemeral_port(&auth_url).expect("the URL carries the callback port");
        assert_eq!(
            auth_url.replace(&port, "<port>"),
            text_at(expected, &["authUrl"])
        );
        let requests = http.requests();
        assert_eq!(
            requests[0].body.replace(&port, "<port>"),
            text_at(&expected["requests"][0], &["body"])
        );
        assert_credential(&token, at(expected, &["expected"]));
    }

    // The refresh: the same JSON request, with no `scope`.
    {
        let http = ScriptedHttp::new(vec![token_json("new-access", "new-refresh", 3600)]);
        let context = context(
            http.clone(),
            &clock,
            &sleeper,
            scripted_random(&[], &[ZERO_UUID]),
        );
        let flow = AnthropicOAuth::new(context);
        let token = flow
            .refresh(
                &OAuthToken {
                    refresh: "old-refresh".to_string(),
                    access: "old-access".to_string(),
                    expires: dpi_ai_core::JsNumber::new(0.0),
                    extra: dpi_ai_core::Extra::new(),
                },
                &Signal::default(),
            )
            .await
            .expect("the refresh completes");
        let expected = at(section, &["refresh"]);
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected"]));
    }

    // A failed exchange, and an unparseable one: the original's message, without its V8 stack.
    {
        let http = ScriptedHttp::new(vec![answer(500, "boom")]);
        let context = context(
            http.clone(),
            &clock,
            &sleeper,
            scripted_random(&[5], &[ZERO_UUID]),
        );
        let flow = AnthropicOAuth::new(context);
        let verifier = verifier_for(5);
        let interaction = ScriptedInteraction::new(vec![
            Box::new(|_| Ok("copy_code".to_string())),
            Box::new(move |_| Ok(format!("the-code#{verifier}"))),
        ]);
        let error = flow
            .login(interaction.as_ref(), None)
            .await
            .expect_err("the exchange fails");
        let expected = at(section, &["exchangeFailure"]);
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_eq!(
            error_message(&error),
            text_at(at(expected, &["expected"]), &["error"])
        );
    }
    {
        let http = ScriptedHttp::new(vec![answer(200, "not-json")]);
        let context = context(
            http.clone(),
            &clock,
            &sleeper,
            scripted_random(&[6], &[ZERO_UUID]),
        );
        let flow = AnthropicOAuth::new(context);
        let verifier = verifier_for(6);
        let interaction = ScriptedInteraction::new(vec![
            Box::new(|_| Ok("copy_code".to_string())),
            Box::new(move |_| Ok(format!("the-code#{verifier}"))),
        ]);
        let error = flow
            .login(interaction.as_ref(), None)
            .await
            .expect_err("the body is not JSON");
        let expected = at(section, &["invalidJson", "expected"]);
        let prefix = text_at(expected, &["prefix"]);
        let message = error_message(&error);
        assert!(message.starts_with(&prefix), "{message}");
        assert!(message.contains("; details="), "{message}");
    }

    // A state that does not match the verifier never reaches the network.
    {
        let http = ScriptedHttp::new(Vec::new());
        let context = context(
            http.clone(),
            &clock,
            &sleeper,
            scripted_random(&[7], &[ZERO_UUID]),
        );
        let flow = AnthropicOAuth::new(context);
        let interaction = ScriptedInteraction::new(vec![
            Box::new(|_| Ok("copy_code".to_string())),
            Box::new(|_| Ok("the-code#wrong-state".to_string())),
        ]);
        let error = flow
            .login(interaction.as_ref(), None)
            .await
            .expect_err("the state mismatches");
        assert_eq!(
            error_message(&error),
            text_at(at(section, &["stateMismatch", "expected"]), &["error"])
        );
        assert!(http.requests().is_empty());
    }
    // An unknown method, and a missing code.
    {
        let context = context(
            no_http(),
            &clock,
            &sleeper,
            scripted_random(&[], &[ZERO_UUID]),
        );
        let flow = AnthropicOAuth::new(context);
        let error = flow
            .login(
                ScriptedInteraction::answering("something-else").as_ref(),
                None,
            )
            .await
            .expect_err("an unknown method");
        assert_eq!(
            error_message(&error),
            text_at(section, &["unknownMethod", "error"])
        );
        let error = flow
            .login(
                ScriptedInteraction::new(vec![
                    Box::new(|_| Ok("copy_code".to_string())),
                    Box::new(|_| Ok("   ".to_string())),
                ])
                .as_ref(),
                None,
            )
            .await
            .expect_err("no code");
        assert_eq!(
            error_message(&error),
            text_at(section, &["missingCode", "error"])
        );
    }
}

/// The callback port inside an authorize URL, whether it is literal or `%3A`-encoded.
fn ephemeral_port(url: &str) -> Option<String> {
    let bytes = url.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let digits_start = if bytes[index] == b':' {
            index + 1
        } else if bytes[index] == b'%' && url.get(index..index + 3) == Some("%3A") {
            index + 3
        } else {
            index += 1;
            continue;
        };
        let mut end = digits_start;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end > digits_start {
            let after = url.get(end..);
            let followed_by_path = after.is_some_and(|rest| {
                rest.starts_with('/') || rest.starts_with('?') || rest.starts_with("%2F")
            });
            if followed_by_path {
                return Some(url[digits_start..end].to_string());
            }
        }
        index = end.max(index + 1);
    }
    None
}

/// Replaces a recorded ephemeral port with `<port>`, as the suite did.
fn normalize_ephemeral_ports(text: &str) -> String {
    if let Some(port) = ephemeral_port(text) {
        text.replace(&port, "<port>")
    } else {
        text.to_string()
    }
}

// ---------------------------------------------------------------------------------------------
// The remaining flows: Codex, ChatGPT, Copilot, Kimi Code, Meta, OpenRouter, Radius, xAI
// ---------------------------------------------------------------------------------------------

/// A random source from explicit fills, for a flow that draws more than once.
fn random_fills(fills: Vec<Vec<u8>>, uuids: &[&str]) -> Arc<ScriptedRandom> {
    Arc::new(ScriptedRandom::new(
        fills,
        uuids.iter().map(|uuid| (*uuid).to_string()).collect(),
    ))
}

/// The state `createState` produces from 16 bytes of `0x5a`.
fn codex_state() -> String {
    "5a".repeat(16)
}

/// The `randomValue` value 32 bytes of `0x5a` produce.
fn base64url_5a() -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([0x5a_u8; 32])
}

/// The response of one scripted request, with the status text a real server would send.
fn response(status: u16, body: &str) -> Answer {
    Answer {
        status,
        status_text: status_text(status).to_string(),
        body: body.to_string(),
    }
}

#[tokio::test]
async fn the_codex_flow_matches_the_original() {
    let _guard = PORT_1455.lock().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let fixture = fixture();
    let section = at(&fixture, &["openaiCodex"]);
    let clock = FixedClock::new(START_MS);
    let sleeper = AdvancingSleeper::new(clock.clone());
    let browser = at(section, &["browser"]);
    let state = codex_state();
    let tokens = || {
        Answer::json(&serde_json::json!({
            "access_token": text_at(browser, &["expected", "access"]),
            "refresh_token": "refresh-token",
            "expires_in": 3600,
        }))
    };
    let manual = {
        let state = state.clone();
        move |_prompt: &AuthPrompt| {
            Ok(format!(
                "http://localhost:1455/auth/callback?code=pasted-code&state={state}"
            ))
        }
    };

    // The browser method: the authorize URL, the exchange, the account id out of the JWT.
    {
        let http = ScriptedHttp::new(vec![tokens()]);
        let context = context(
            http.clone(),
            &clock,
            &sleeper,
            random_fills(vec![fill_for(0), vec![0x5a; 16]], &[]),
        );
        let flow = OpenAICodexOAuth::new(context);
        let interaction = ScriptedInteraction::new(vec![
            Box::new(|_| Ok("browser".to_string())),
            Box::new(manual.clone()),
        ]);
        let token = flow
            .login(interaction.as_ref(), None)
            .await
            .expect("the login completes");
        let auth_url = interaction.auth_url().expect("an authorization URL");
        assert_eq!(
            auth_url.replace(&state, "<state>"),
            text_at(browser, &["authUrl"])
        );
        assert_eq!(
            state.len(),
            browser["stateLength"].as_u64().expect("a length") as usize
        );
        assert_prompts(&interaction.prompts(), at(browser, &["prompts"]));
        assert_requests(&http.requests(), at(browser, &["requests"]));
        assert_credential(&token, at(browser, &["expected"]));
    }
    release_port().await;

    // The app's agent name becomes the originator.
    {
        let http = ScriptedHttp::new(vec![tokens()]);
        let context = context(
            http.clone(),
            &clock,
            &sleeper,
            random_fills(vec![fill_for(0), vec![0x5a; 16]], &[]),
        );
        let flow = OpenAICodexOAuth::new(context);
        let interaction = ScriptedInteraction::new(vec![
            Box::new(|_| Ok("browser".to_string())),
            Box::new(manual.clone()),
        ]);
        flow.login(
            interaction.as_ref(),
            Some(&LoginOptions {
                device_id: None,
                agent_name: Some("my-app".to_string()),
            }),
        )
        .await
        .expect("the login completes");
        let auth_url = url::Url::parse(&interaction.auth_url().expect("a URL")).expect("a URL");
        assert_eq!(
            auth_url
                .query_pairs()
                .find(|(name, _)| name == "originator")
                .map(|(_, value)| value.into_owned()),
            optional_text(section, &["originator"])
        );
    }
    release_port().await;

    // A token without the account claim is refused.
    {
        let http = ScriptedHttp::new(vec![Answer::json(&serde_json::json!({
            "access_token": "not.a.jwt",
            "refresh_token": "r",
            "expires_in": 3600,
        }))]);
        let context = context(
            http.clone(),
            &clock,
            &sleeper,
            random_fills(vec![fill_for(0), vec![0x5a; 16]], &[]),
        );
        let flow = OpenAICodexOAuth::new(context);
        let interaction = ScriptedInteraction::new(vec![
            Box::new(|_| Ok("browser".to_string())),
            Box::new(manual),
        ]);
        let error = flow
            .login(interaction.as_ref(), None)
            .await
            .expect_err("the token has no account id");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &["withoutAccountId"]))
        );
    }
    release_port().await;

    // The refresh rotates both tokens and keeps the account id.
    {
        let http = ScriptedHttp::new(vec![tokens()]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = OpenAICodexOAuth::new(context);
        let token = flow
            .refresh(
                &OAuthToken {
                    refresh: "old-refresh".to_string(),
                    access: "old".to_string(),
                    expires: dpi_ai_core::JsNumber::new(0.0),
                    extra: dpi_ai_core::Extra::new(),
                },
                &Signal::default(),
            )
            .await
            .expect("the refresh completes");
        let expected = at(section, &["refresh"]);
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected", "value"]));
    }
    {
        let http = ScriptedHttp::new(vec![response(401, "could not validate")]);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = OpenAICodexOAuth::new(context);
        let error = flow
            .refresh(
                &OAuthToken {
                    refresh: "old".to_string(),
                    access: "old".to_string(),
                    expires: dpi_ai_core::JsNumber::new(0.0),
                    extra: dpi_ai_core::Extra::new(),
                },
                &Signal::default(),
            )
            .await
            .expect_err("the refresh fails");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &["refreshFailure"]))
        );
    }

    // The device grant: one pending poll, the authorization code, the exchange.
    {
        let (clock, sleeper) = {
            let clock = FixedClock::new(START_MS);
            let sleeper = AdvancingSleeper::new(clock.clone());
            (clock, sleeper)
        };
        let http = ScriptedHttp::new(vec![
            Answer::json(&serde_json::json!({
                "device_auth_id": "device-auth-id",
                "user_code": "ABCD-1234",
                "interval": "5",
            })),
            response(
                403,
                r#"{"error":{"code":"deviceauth_authorization_pending"}}"#,
            ),
            Answer::json(&serde_json::json!({
                "authorization_code": "device-code",
                "code_verifier": "device-verifier",
            })),
            tokens(),
        ]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = OpenAICodexOAuth::new(context);
        let interaction = ScriptedInteraction::answering("device_code");
        let token = flow
            .login(interaction.as_ref(), None)
            .await
            .expect("the device grant completes");
        let expected = at(section, &["device"]);
        assert_device_events(
            &interaction.events(),
            &Value::Array(vec![expected["deviceEvent"].clone()]),
        );
        assert_eq!(
            timings(
                &serde_json::json!({"timings": expected["timings"]}),
                "timings"
            ),
            sleeper.delays()
        );
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected", "value"]));
    }
    // Device-start and poll failures.
    for (name, answers) in [
        ("deviceNotEnabled", vec![response(404, "")]),
        (
            "deviceInvalidInterval",
            vec![response(
                200,
                r#"{"device_auth_id":"id","user_code":"CODE","interval":-1}"#,
            )],
        ),
        (
            "devicePollFailure",
            vec![
                Answer::json(&serde_json::json!({
                    "device_auth_id": "id",
                    "user_code": "CODE",
                    "interval": 5,
                })),
                response(
                    500,
                    r#"{"error":"server_error","error_description":"try again later"}"#,
                ),
            ],
        ),
    ] {
        let clock = FixedClock::new(START_MS);
        let sleeper = AdvancingSleeper::new(clock.clone());
        let http = ScriptedHttp::new(answers);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = OpenAICodexOAuth::new(context);
        let error = flow
            .login(ScriptedInteraction::answering("device_code").as_ref(), None)
            .await
            .expect_err("the device flow fails");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &[name])),
            "{name}"
        );
    }

    let context = context(no_http(), &clock, &sleeper, scripted_random(&[], &[]));
    let flow = OpenAICodexOAuth::new(context);
    assert_eq!(flow.name(), text_at(section, &["name"]));
    assert!(flow.is_subscription());
    let auth = flow
        .to_auth(&OAuthToken {
            access: "token".to_string(),
            refresh: "r".to_string(),
            expires: dpi_ai_core::JsNumber::new(0.0),
            extra: dpi_ai_core::Extra::new(),
        })
        .await
        .expect("toAuth");
    assert_eq!(
        auth.api_key.as_deref(),
        optional_text(section, &["toAuth", "apiKey"]).as_deref()
    );
}

#[tokio::test]
async fn the_chatgpt_flow_matches_the_original() {
    let _guard = PORT_1455.lock().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let fixture = fixture();
    let section = at(&fixture, &["openaiChatGpt"]);
    let login = at(section, &["login"]);
    let clock = FixedClock::new(START_MS);
    let sleeper = AdvancingSleeper::new(clock.clone());
    let state = base64url_5a();
    let device_id = "e61bbe28-07ef-466d-8e5d-a344f94ab305";
    let scope = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
    let tokens = || {
        Answer::json(&serde_json::json!({
            "access_token": "access-token",
            "refresh_token": "refresh-token",
            "expires_in": 3600,
            "id_token": "id-token",
            "scope": scope,
        }))
    };
    let redirect = |state: String, client_id: Option<&'static str>| {
        move |prompt: &AuthPrompt| match prompt {
            AuthPrompt::ManualCode { placeholder, .. } => {
                let mut url = format!(
                    "{}?code=authorization-code&state={state}",
                    placeholder.as_deref().unwrap_or_default()
                );
                if let Some(client_id) = client_id {
                    url.push_str(&format!("&client_id={client_id}"));
                }
                Ok(url)
            }
            other => Err(ModelsError::new(
                dpi_ai::auth::ModelsErrorCode::Oauth,
                format!("unexpected prompt {other:?}"),
            )),
        }
    };
    let fills = || random_fills(vec![fill_for(2), vec![0x5a; 32], vec![0x5a; 32]], &[]);

    // The happy path: the registration callback carries the issued client id.
    {
        let http = ScriptedHttp::new(vec![tokens()]);
        let context = context(http.clone(), &clock, &sleeper, fills());
        let flow = OpenAIChatGPTOAuth::new(context);
        let interaction = ScriptedInteraction::new(vec![Box::new(redirect(
            state.clone(),
            Some("oaiapp_issued"),
        ))]);
        let token = flow
            .login(
                interaction.as_ref(),
                Some(&LoginOptions {
                    device_id: Some(device_id.to_string()),
                    agent_name: None,
                }),
            )
            .await
            .expect("the login completes");
        let auth_url = interaction.auth_url().expect("an authorization URL");
        assert_eq!(
            auth_url
                .replace(&format!("nonce={state}"), "nonce=<nonce>")
                .replace(&format!("state={state}"), "state=<state>")
                .replace(
                    &format!("code_challenge={}", challenge_for(2)),
                    "code_challenge=<challenge>"
                ),
            text_at(login, &["authUrl"])
        );
        assert_prompts(&interaction.prompts(), at(login, &["prompts"]));
        assert_requests(&http.requests(), at(login, &["requests"]));
        assert_credential(&token, at(login, &["expected"]));
    }
    release_port().await;

    // The agent-name hint.
    {
        let http = ScriptedHttp::new(vec![tokens()]);
        let context = context(http, &clock, &sleeper, fills());
        let flow = OpenAIChatGPTOAuth::new(context);
        let interaction = ScriptedInteraction::new(vec![Box::new(redirect(
            state.clone(),
            Some("oaiapp_issued"),
        ))]);
        flow.login(
            interaction.as_ref(),
            Some(&LoginOptions {
                device_id: Some(device_id.to_string()),
                agent_name: Some("my-app".to_string()),
            }),
        )
        .await
        .expect("the login completes");
        let auth_url = url::Url::parse(&interaction.auth_url().expect("a URL")).expect("a URL");
        assert_eq!(
            auth_url
                .query_pairs()
                .find(|(name, _)| name == "agent_name_hint")
                .map(|(_, value)| value.into_owned()),
            optional_text(section, &["agentNameHint"])
        );
    }
    release_port().await;

    // A missing issued client id, and a grant without the direct-token scope.
    for (name, answer, client_id) in [
        ("withoutClientId", tokens(), None),
        (
            "withoutDirectScope",
            Answer::json(&serde_json::json!({
                "access_token": "access-token",
                "refresh_token": "refresh-token",
                "expires_in": 3600,
                "id_token": "id-token",
                "scope": "openid profile email offline_access resource.invoke",
            })),
            Some("oaiapp_issued"),
        ),
    ] {
        let http = ScriptedHttp::new(vec![answer]);
        let context = context(http, &clock, &sleeper, fills());
        let flow = OpenAIChatGPTOAuth::new(context);
        let interaction =
            ScriptedInteraction::new(vec![Box::new(redirect(state.clone(), client_id))]);
        let error = flow
            .login(
                interaction.as_ref(),
                Some(&LoginOptions {
                    device_id: Some(device_id.to_string()),
                    agent_name: None,
                }),
            )
            .await
            .expect_err("the login is refused");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &[name])),
            "{name}"
        );
        release_port().await;
    }

    // A missing or malformed device id never starts authorization.
    for (name, device_id) in [
        ("withoutDeviceId", None),
        ("nonUuidDeviceId", Some("not-a-uuid".to_string())),
    ] {
        let context = context(no_http(), &clock, &sleeper, fills());
        let flow = OpenAIChatGPTOAuth::new(context);
        let interaction =
            ScriptedInteraction::new(vec![Box::new(redirect(state.clone(), Some("x")))]);
        let error = flow
            .login(
                interaction.as_ref(),
                Some(&LoginOptions {
                    device_id,
                    agent_name: None,
                }),
            )
            .await
            .expect_err("the login is refused");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &[name])),
            "{name}"
        );
    }

    // A pasted input that is not the registered redirect.
    for (name, pasted) in [
        ("manualNotAUrl", "just-a-code"),
        (
            "manualWrongPath",
            "http://127.0.0.1:1455/other?code=c&state=s",
        ),
    ] {
        release_port().await;
        let context = context(no_http(), &clock, &sleeper, fills());
        let flow = OpenAIChatGPTOAuth::new(context);
        let interaction = ScriptedInteraction::answering(pasted);
        let error = flow
            .login(
                interaction.as_ref(),
                Some(&LoginOptions {
                    device_id: Some(device_id.to_string()),
                    agent_name: None,
                }),
            )
            .await
            .expect_err("the paste is refused");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &[name])),
            "{name}"
        );
    }
    release_port().await;

    // The refresh carries the issued client id and stores the replacement scopes.
    {
        let http = ScriptedHttp::new(vec![Answer::json(&serde_json::json!({
            "access_token": "new-access",
            "refresh_token": "new-refresh",
            "expires_in": 3600,
            "id_token": "id-token",
            "scope": scope,
        }))]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = OpenAIChatGPTOAuth::new(context);
        let mut extra = dpi_ai_core::Extra::new();
        extra.insert("clientId", "oaiapp_existing");
        extra.insert(
            "scopes",
            dpi_ai_core::json::JsonValue::Array(vec![
                dpi_ai_core::json::JsonValue::String("openid".to_string()),
                dpi_ai_core::json::JsonValue::String("profile".to_string()),
            ]),
        );
        let token = flow
            .refresh(
                &OAuthToken {
                    refresh: "old-refresh".to_string(),
                    access: "old-access".to_string(),
                    expires: dpi_ai_core::JsNumber::new(0.0),
                    extra,
                },
                &Signal::default(),
            )
            .await
            .expect("the refresh completes");
        let expected = at(section, &["refresh"]);
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected", "value"]));
    }
    // A response without a rotated refresh token, and a credential without the client id.
    {
        let http = ScriptedHttp::new(vec![Answer::json(&serde_json::json!({
            "access_token": "access-token",
            "expires_in": 3600,
            "id_token": "id-token",
            "scope": scope,
        }))]);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = OpenAIChatGPTOAuth::new(context);
        let mut extra = dpi_ai_core::Extra::new();
        extra.insert("clientId", "oaiapp");
        let error = flow
            .refresh(
                &OAuthToken {
                    refresh: "old".to_string(),
                    access: "old".to_string(),
                    expires: dpi_ai_core::JsNumber::new(0.0),
                    extra,
                },
                &Signal::default(),
            )
            .await
            .expect_err("the refresh token did not rotate");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &["refreshWithoutRotation"]))
        );
    }
    {
        let context = context(no_http(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = OpenAIChatGPTOAuth::new(context);
        let error = flow
            .refresh(
                &OAuthToken {
                    refresh: "old".to_string(),
                    access: "old".to_string(),
                    expires: dpi_ai_core::JsNumber::new(0.0),
                    extra: dpi_ai_core::Extra::new(),
                },
                &Signal::default(),
            )
            .await
            .expect_err("there is no client id");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &["refreshWithoutClientId"]))
        );
    }

    let context = context(no_http(), &clock, &sleeper, scripted_random(&[], &[]));
    let flow = OpenAIChatGPTOAuth::new(context);
    assert_eq!(flow.name(), text_at(section, &["name"]));
    assert!(flow.is_subscription());
    assert_eq!(
        flow.login_label(),
        optional_text(section, &["loginLabel"]).as_deref()
    );
}

#[tokio::test]
async fn the_copilot_flow_matches_the_original() {
    let fixture = fixture();
    let section = at(&fixture, &["githubCopilot"]);
    let clock = FixedClock::new(START_MS);
    let sleeper = AdvancingSleeper::new(clock.clone());
    let known: Vec<String> = at(section, &["knownModelIds"])
        .as_array()
        .expect("known ids")
        .iter()
        .map(|id| id.as_str().expect("an id").to_string())
        .collect();
    let device = || {
        Answer::json(&serde_json::json!({
            "device_code": "device-code",
            "user_code": "ABCD-EFGH",
            "verification_uri": "https://github.com/login/device",
            "interval": 1,
            "expires_in": 900,
        }))
    };
    let copilot_token = || {
        Answer::json(&serde_json::json!({
            "token": "tid=test;exp=9999999999;proxy-ep=proxy.individual.githubcopilot.com;",
            "expires_at": 9_999_999_999_i64,
        }))
    };
    // The catalog the suite served: two models dpi knows, a remote one, decision models, and a
    // tool-incapable model.
    let catalog = || {
        Answer::json(&serde_json::json!({ "data": [
            {"id": "claude-sonnet-4.6", "model_picker_enabled": true,
             "policy": {"state": "enabled"}, "capabilities": {"supports": {"tool_calls": true}}},
            {"id": "claude-opus-4.6", "model_picker_enabled": true,
             "policy": {"state": "unconfigured"}, "capabilities": {"supports": {"tool_calls": true}}},
            {"id": "gpt-5.5", "model_picker_enabled": false,
             "policy": {"state": "enabled"}, "capabilities": {"supports": {"tool_calls": true}}},
            {"id": "remote-only-model", "model_picker_enabled": true,
             "policy": {"state": "unconfigured"}, "capabilities": {"supports": {"tool_calls": true}}},
            {"id": "decisions-model", "model_picker_enabled": false,
             "capabilities": {"type": "decisions", "supports": {}}},
            {"id": "disabled-decisions", "model_picker_enabled": false,
             "policy": {"state": "disabled"}, "capabilities": {"type": "decisions", "supports": {}}},
            {"id": "tool-incapable", "model_picker_enabled": true,
             "policy": {"state": "unconfigured"}, "capabilities": {"supports": {"tool_calls": false}}}
        ] }))
    };

    // The login: device grant, Copilot token, catalog, one policy update.
    {
        let http = ScriptedHttp::new(vec![
            device(),
            Answer::json(&serde_json::json!({ "access_token": "ghu_refresh_token" })),
            copilot_token(),
            catalog(),
            response(200, ""),
        ]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = GitHubCopilotOAuth::new(context, known.clone());
        let interaction = ScriptedInteraction::answering("");
        let token = flow
            .login(interaction.as_ref(), None)
            .await
            .expect("the login completes");
        let expected = at(section, &["login"]);
        assert_prompts(&interaction.prompts(), at(expected, &["prompts"]));
        assert_device_events(&interaction.events(), at(expected, &["events"]));
        assert_progress(
            &interaction.events(),
            &at(expected, &["events"])
                .as_array()
                .expect("events")
                .iter()
                .filter(|event| event["type"] == "progress")
                .map(|event| text_at(event, &["message"]))
                .collect::<Vec<String>>(),
        );
        assert_eq!(
            timings(
                &serde_json::json!({"timings": expected["timings"]}),
                "timings"
            ),
            sleeper.delays()
        );
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected"]));
    }

    // An enterprise domain moves every URL to that host.
    {
        let http = ScriptedHttp::new(vec![
            device(),
            Answer::json(&serde_json::json!({ "access_token": "ghu_refresh_token" })),
            copilot_token(),
            Answer::json(&serde_json::json!({ "data": [] })),
        ]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = GitHubCopilotOAuth::new(context, known.clone());
        flow.login(
            ScriptedInteraction::answering("https://company.ghe.com").as_ref(),
            None,
        )
        .await
        .expect("the login completes");
        let urls: Vec<String> = http
            .requests()
            .iter()
            .map(|request| request.url.clone())
            .collect();
        let expected: Vec<String> = at(section, &["enterprise", "requests"])
            .as_array()
            .expect("urls")
            .iter()
            .map(|url| url.as_str().expect("a url").to_string())
            .collect();
        assert_eq!(urls, expected);
    }

    // An invalid domain and an untrusted verification URI are refused.
    {
        let http = ScriptedHttp::new(Vec::new());
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = GitHubCopilotOAuth::new(context, known.clone());
        let error = flow
            .login(
                ScriptedInteraction::answering("not a domain").as_ref(),
                None,
            )
            .await
            .expect_err("the domain is invalid");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &["invalidDomain"]))
        );
        assert!(http.requests().is_empty());
    }
    {
        let http = ScriptedHttp::new(vec![Answer::json(&serde_json::json!({
            "device_code": "d",
            "user_code": "U",
            "verification_uri": "$(id>/tmp/pwned)",
            "interval": 1,
            "expires_in": 900,
        }))]);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = GitHubCopilotOAuth::new(context, known.clone());
        let error = flow
            .login(ScriptedInteraction::answering("").as_ref(), None)
            .await
            .expect_err("the URI is untrusted");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &["untrustedVerificationUri"]))
        );
    }

    // The refresh re-derives the catalog, keeps the enterprise domain, and does not retry a throttle.
    let refresh = |answers: Vec<Answer>, enterprise: Option<&str>| {
        let http = ScriptedHttp::new(answers);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = GitHubCopilotOAuth::new(context, known.clone());
        let mut extra = dpi_ai_core::Extra::new();
        if let Some(enterprise) = enterprise {
            extra.insert("enterpriseUrl", enterprise);
        }
        let requests_from = http.clone();
        async move {
            let result = flow
                .refresh(
                    &OAuthToken {
                        refresh: "ghu_refresh_token".to_string(),
                        access: "old-access".to_string(),
                        expires: dpi_ai_core::JsNumber::new(0.0),
                        extra,
                    },
                    &Signal::default(),
                )
                .await;
            (requests_from, result)
        }
    };
    {
        let (http, result) = refresh(
            vec![
                copilot_token(),
                Answer::json(&serde_json::json!({"data": [
                    {"id": "claude-sonnet-4.6", "model_picker_enabled": true,
                     "capabilities": {"type": "chat", "supports": {"tool_calls": true}}},
                    {"id": "decisions-model", "model_picker_enabled": false,
                     "capabilities": {"type": "decisions", "supports": {}}},
                    {"id": "disabled-decisions", "model_picker_enabled": false,
                     "policy": {"state": "disabled"}, "capabilities": {"type": "decisions", "supports": {}}}
                ]})),
            ],
            None,
        )
        .await;
        let expected = at(section, &["refresh"]);
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(
            &result.expect("the refresh completes"),
            at(expected, &["expected"]),
        );
    }
    {
        let (http, result) = refresh(
            vec![
                copilot_token(),
                Answer::json(&serde_json::json!({"data": []})),
            ],
            Some("company.ghe.com"),
        )
        .await;
        let expected = at(section, &["refreshEnterprise"]);
        let urls: Vec<String> = http
            .requests()
            .iter()
            .map(|request| request.url.clone())
            .collect();
        let expected_urls: Vec<String> = at(expected, &["requests"])
            .as_array()
            .expect("requests")
            .iter()
            .map(|request| text_at(request, &["url"]))
            .collect();
        assert_eq!(urls, expected_urls);
        assert_credential(
            &result.expect("the refresh completes"),
            at(expected, &["expected"]),
        );
    }
    {
        let (http, result) = refresh(
            vec![
                copilot_token(),
                Answer {
                    status: 429,
                    status_text: String::new(),
                    body: r#"{"error":"too many requests"}"#.to_string(),
                },
            ],
            None,
        )
        .await;
        assert_eq!(
            http.requests().len(),
            2,
            "a throttled catalog is not retried"
        );
        assert_eq!(
            error_message(&result.expect_err("the refresh fails")),
            fixture_error(at(section, &["refreshThrottled", "expected"]))
        );
    }

    // `toAuth`: the token's proxy endpoint, the enterprise domain, or the default.
    let context = context(no_http(), &clock, &sleeper, scripted_random(&[], &[]));
    let flow = GitHubCopilotOAuth::new(context, known);
    for (name, access, enterprise) in [
        (
            "proxy",
            "tid=abc;exp=123;proxy-ep=proxy.enterprise.example;rest",
            None,
        ),
        ("enterprise", "no-proxy-ep", Some("https://company.ghe.com")),
        ("individual", "no-proxy-ep", None),
    ] {
        let mut extra = dpi_ai_core::Extra::new();
        if let Some(enterprise) = enterprise {
            extra.insert("enterpriseUrl", enterprise);
        }
        let auth = flow
            .to_auth(&OAuthToken {
                access: access.to_string(),
                refresh: "r".to_string(),
                expires: dpi_ai_core::JsNumber::new(0.0),
                extra,
            })
            .await
            .expect("toAuth");
        let expected = at(section, &["toAuth", name]);
        assert_eq!(
            auth.api_key.as_deref(),
            optional_text(expected, &["apiKey"]).as_deref()
        );
        assert_eq!(
            auth.base_url.as_deref(),
            optional_text(expected, &["baseUrl"]).as_deref()
        );
    }
    assert_eq!(flow.name(), text_at(section, &["name"]));
    assert!(flow.is_subscription());
}

#[tokio::test]
async fn the_kimi_coding_flow_matches_the_original() {
    let fixture = fixture();
    let section = at(&fixture, &["kimiCoding"]);
    // Each recorded case starts at the suite's clock origin.
    let fresh = || {
        let clock = FixedClock::new(START_MS);
        let sleeper = AdvancingSleeper::new(clock.clone());
        (clock, sleeper)
    };
    let device = || {
        Answer::json(&serde_json::json!({
            "user_code": "ABCD-1234",
            "device_code": "device-code-123",
            "verification_uri": "https://www.kimi.com/code",
            "verification_uri_complete": "https://www.kimi.com/code?user_code=ABCD-1234",
            "interval": 5,
            "expires_in": 600,
        }))
    };
    let refresh_token = || OAuthToken {
        refresh: "old-refresh".to_string(),
        access: "old-access".to_string(),
        expires: dpi_ai_core::JsNumber::new(0.0),
        extra: dpi_ai_core::Extra::new(),
    };

    // The login: one pending poll, then the pair.
    {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![
            device(),
            response(400, r#"{"error":"authorization_pending"}"#),
            token_json("access-token", "refresh-token", 3600),
        ]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = KimiCodingOAuth::new(context);
        let interaction = ScriptedInteraction::new(Vec::new());
        let token = flow
            .login(interaction.as_ref(), None)
            .await
            .expect("the login completes");
        let expected = at(section, &["login"]);
        assert_device_events(&interaction.events(), at(expected, &["events"]));
        assert_eq!(
            timings(
                &serde_json::json!({"timings": expected["timings"]}),
                "timings"
            ),
            sleeper.delays()
        );
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected"]));
    }
    // The host override, with its trailing slash removed.
    {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![
            Answer::json(&serde_json::json!({
                "user_code": "ABCD-1234",
                "device_code": "device-code-123",
                "verification_uri": "https://www.kimi.com/code",
                "verification_uri_complete": "https://www.kimi.com/code?user_code=ABCD-1234",
                "interval": 1,
                "expires_in": 60,
            })),
            token_json("a", "r", 60),
        ]);
        let context = OAuthContext::new(http.clone())
            .with_clock(clock.clock())
            .with_sleeper(sleeper.clone())
            .with_random(scripted_random(&[], &[]))
            .with_env(Arc::new(FixedOAuthEnv::new([(
                "KIMI_CODE_OAUTH_HOST",
                "https://auth.example.com/",
            )])));
        let flow = KimiCodingOAuth::new(context);
        let token = flow
            .login(ScriptedInteraction::new(Vec::new()).as_ref(), None)
            .await
            .expect("the login completes");
        let expected = at(section, &["hostOverride"]);
        let urls: Vec<String> = http
            .requests()
            .iter()
            .map(|request| request.url.clone())
            .collect();
        let expected_urls: Vec<String> = at(expected, &["urls"])
            .as_array()
            .expect("urls")
            .iter()
            .map(|url| url.as_str().expect("a url").to_string())
            .collect();
        assert_eq!(urls, expected_urls);
        assert_credential(&token, at(expected, &["expected"]));
    }
    // Expired and denied grants.
    for (name, body) in [
        ("expired", r#"{"error":"expired_token"}"#),
        ("denied", r#"{"error":"access_denied"}"#),
    ] {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![device(), response(400, body)]);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = KimiCodingOAuth::new(context);
        let error = flow
            .login(ScriptedInteraction::new(Vec::new()).as_ref(), None)
            .await
            .expect_err("the grant fails");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &[name])),
            "{name}"
        );
    }
    // The refresh: rotated, a 429 retried, `invalid_grant` final, and exhausted 5xx retries.
    {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![token_json("new-access", "new-refresh", 3600)]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = KimiCodingOAuth::new(context);
        let token = flow
            .refresh(&refresh_token(), &Signal::default())
            .await
            .expect("the refresh completes");
        let expected = at(section, &["refresh"]);
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected", "value"]));
    }
    {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![
            response(429, r#"{"error":"temporarily_unavailable"}"#),
            token_json("a", "r", 60),
        ]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = KimiCodingOAuth::new(context);
        flow.refresh(&refresh_token(), &Signal::default())
            .await
            .expect("the retry succeeds");
        let expected = at(section, &["refreshRetry"]);
        assert_eq!(http.requests().len(), 2);
        assert_eq!(
            timings(
                &serde_json::json!({"timings": expected["timings"]}),
                "timings"
            ),
            sleeper.delays()
        );
    }
    {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![response(400, r#"{"error":"invalid_grant"}"#)]);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = KimiCodingOAuth::new(context);
        let error = flow
            .refresh(&refresh_token(), &Signal::default())
            .await
            .expect_err("invalid_grant is final");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &["refreshInvalidGrant"]))
        );
    }
    {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![
            response(503, "unavailable"),
            response(503, "unavailable"),
            response(503, "unavailable"),
            response(503, "unavailable"),
        ]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = KimiCodingOAuth::new(context);
        let error = flow
            .refresh(&refresh_token(), &Signal::default())
            .await
            .expect_err("the retries are exhausted");
        let expected = at(section, &["refreshExhausted"]);
        assert_eq!(http.requests().len(), 4);
        assert_eq!(
            timings(
                &serde_json::json!({"timings": expected["timings"]}),
                "timings"
            ),
            sleeper.delays()
        );
        assert_eq!(error_message(&error), fixture_error(expected));
    }

    let (clock, sleeper) = fresh();
    let context = context(no_http(), &clock, &sleeper, scripted_random(&[], &[]));
    let flow = KimiCodingOAuth::new(context);
    assert_eq!(flow.name(), text_at(section, &["name"]));
    assert_eq!(
        flow.login_label(),
        optional_text(section, &["loginLabel"]).as_deref()
    );
    assert!(flow.is_subscription());
    let auth = flow
        .to_auth(&OAuthToken {
            access: "token".to_string(),
            refresh: "r".to_string(),
            expires: dpi_ai_core::JsNumber::new(0.0),
            extra: dpi_ai_core::Extra::new(),
        })
        .await
        .expect("toAuth");
    assert_eq!(
        auth.headers
            .as_ref()
            .and_then(|headers| headers.get("Authorization"))
            .map(|value| value.as_deref().unwrap_or_default()),
        optional_text(section, &["toAuth", "headers", "Authorization"]).as_deref()
    );
}

#[tokio::test]
async fn the_meta_flow_matches_the_original() {
    let fixture = fixture();
    let section = at(&fixture, &["meta"]);
    let fresh = || {
        let clock = FixedClock::new(START_MS);
        let sleeper = AdvancingSleeper::new(clock.clone());
        (clock, sleeper)
    };
    let device = || {
        Answer::json(&serde_json::json!({
            "device_code": "device-code-123",
            "user_code": "ABCD-1234",
            "verification_uri": "https://auth.meta.com/oauth/device/",
            "verification_uri_complete": "https://auth.meta.com/oauth/device/?code=ABCD-1234",
            "interval": 5,
            "expires_in": 600,
        }))
    };

    // The login: the device grant, then the identity token minted into a key.
    {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![
            device(),
            response(400, r#"{"error":"authorization_pending"}"#),
            Answer::json(
                &serde_json::json!({"access_token": "identity-token", "token_type": "Bearer"}),
            ),
            Answer::json(&serde_json::json!({"api_key": "LLM|minted-key"})),
        ]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = MetaOAuth::new(context);
        let interaction = ScriptedInteraction::new(Vec::new());
        let token = flow
            .login(interaction.as_ref(), None)
            .await
            .expect("the login completes");
        let expected = at(section, &["login"]);
        assert_device_events(&interaction.events(), at(expected, &["events"]));
        assert_progress(
            &interaction.events(),
            &at(expected, &["events"])
                .as_array()
                .expect("events")
                .iter()
                .filter(|event| event["type"] == "progress")
                .map(|event| text_at(event, &["message"]))
                .collect::<Vec<String>>(),
        );
        assert_eq!(
            timings(
                &serde_json::json!({"timings": expected["timings"]}),
                "timings"
            ),
            sleeper.delays()
        );
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected"]));
    }
    // The refresh re-mints the key from the identity token.
    {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![Answer::json(
            &serde_json::json!({"api_key": "LLM|fresh-key"}),
        )]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = MetaOAuth::new(context);
        let token = flow
            .refresh(
                &OAuthToken {
                    refresh: "identity-token".to_string(),
                    access: "LLM|old-key".to_string(),
                    expires: dpi_ai_core::JsNumber::new(1.0),
                    extra: dpi_ai_core::Extra::new(),
                },
                &Signal::default(),
            )
            .await
            .expect("the refresh completes");
        let expected = at(section, &["refresh"]);
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected", "value"]));
    }
    // No key issued, and a dead session.
    for (name, status, body) in [
        (
            "refreshNoKey",
            200,
            r#"{"require_payment":true,"action_url":"https://dev.meta.ai/billing"}"#,
        ),
        (
            "refreshExpired",
            401,
            r#"{"error_description":"token expired"}"#,
        ),
    ] {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![response(status, body)]);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = MetaOAuth::new(context);
        let error = flow
            .refresh(
                &OAuthToken {
                    refresh: "identity-token".to_string(),
                    access: "old".to_string(),
                    expires: dpi_ai_core::JsNumber::new(1.0),
                    extra: dpi_ai_core::Extra::new(),
                },
                &Signal::default(),
            )
            .await
            .expect_err("the refresh fails");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &[name])),
            "{name}"
        );
    }

    let (clock, sleeper) = fresh();
    let context = context(no_http(), &clock, &sleeper, scripted_random(&[], &[]));
    let flow = MetaOAuth::new(context);
    assert_eq!(flow.name(), text_at(section, &["name"]));
    assert_eq!(
        flow.login_label(),
        optional_text(section, &["loginLabel"]).as_deref()
    );
    assert!(flow.is_subscription());
}

#[tokio::test]
async fn the_openrouter_flow_matches_the_original() {
    let fixture = fixture();
    let section = at(&fixture, &["openrouter"]);
    let clock = FixedClock::new(START_MS);
    let sleeper = AdvancingSleeper::new(clock.clone());
    let keys = || Answer::json(&serde_json::json!({ "key": "sk-or-test" }));
    // The pasted redirect URL is the callback the flow registered, plus a code.
    let paste = |prompt: &AuthPrompt| match prompt {
        AuthPrompt::ManualCode { placeholder, .. } => Ok(format!(
            "{}?code=manual-code",
            placeholder.as_deref().unwrap_or_default()
        )),
        other => Err(ModelsError::new(
            dpi_ai::auth::ModelsErrorCode::Oauth,
            format!("unexpected prompt {other:?}"),
        )),
    };
    let fills = || random_fills(vec![fill_for(3)], &[ZERO_UUID]);

    // The manual path: the authorize URL, the exchange, the permanent key.
    {
        let http = ScriptedHttp::new(vec![keys()]);
        let context = context(http.clone(), &clock, &sleeper, fills());
        let flow = OpenRouterOAuth::new(context);
        let interaction = ScriptedInteraction::new(vec![Box::new(paste)]);
        let token = flow
            .login(interaction.as_ref(), None)
            .await
            .expect("the login completes");
        let expected = at(section, &["manual"]);
        let auth_url =
            url::Url::parse(&interaction.auth_url().expect("an authorization URL")).expect("a URL");
        assert_eq!(
            auth_url.origin().ascii_serialization(),
            "https://openrouter.ai"
        );
        assert_eq!(auth_url.path(), "/auth");
        assert_eq!(
            auth_url
                .query_pairs()
                .find(|(name, _)| name == "code_challenge")
                .map(|(_, value)| value.into_owned())
                .as_deref(),
            Some(challenge_for(3).as_str())
        );
        assert_eq!(
            auth_url
                .query_pairs()
                .find(|(name, _)| name == "callback_url")
                .map(|(_, value)| value.into_owned())
                .and_then(|url| url::Url::parse(&url).ok())
                .map(|url| url.path().to_string()),
            Some(format!("/oauth/callback/{ZERO_UUID}"))
        );
        let prompts = interaction.prompts();
        let recorded = at(expected, &["prompts"]).as_array().expect("prompts");
        assert_eq!(prompts.len(), recorded.len());
        for (prompt, recorded) in prompts.iter().zip(recorded) {
            let shape = prompt_shape(prompt);
            assert_eq!(shape["type"], recorded["type"]);
            assert_eq!(shape["message"], recorded["message"]);
            let placeholder = shape["placeholder"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            assert_eq!(
                normalize_ephemeral_ports(&placeholder),
                text_at(recorded, &["placeholder"])
            );
        }
        // The callback port is ephemeral: the actual message carries it, the fixture says `<port>`.
        let progress: Vec<String> = interaction
            .events()
            .into_iter()
            .filter_map(|event| match event {
                AuthEvent::Progress { message } => Some(normalize_ephemeral_ports(&message)),
                _ => None,
            })
            .collect();
        assert_eq!(
            progress,
            at(expected, &["progress"])
                .as_array()
                .expect("progress")
                .iter()
                .map(|message| message.as_str().expect("a message").to_string())
                .collect::<Vec<String>>()
        );
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected"]));
    }
    // An exchange failure, and a response without a key.
    for (name, answer_value) in [
        (
            "exchangeFailure",
            response(403, r#"{"error":{"message":"invalid code"}}"#),
        ),
        (
            "withoutKey",
            Answer::json(&serde_json::json!({ "user_id": "user-1" })),
        ),
    ] {
        let http = ScriptedHttp::new(vec![answer_value]);
        let context = context(http.clone(), &clock, &sleeper, fills());
        let flow = OpenRouterOAuth::new(context);
        let error = flow
            .login(
                ScriptedInteraction::new(vec![Box::new(paste)]).as_ref(),
                None,
            )
            .await
            .expect_err("the exchange fails");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &[name])),
            "{name}"
        );
        assert_eq!(http.requests().len(), 1);
    }
    // An empty paste never reaches the network.
    {
        let http = ScriptedHttp::new(vec![keys()]);
        let context = context(http.clone(), &clock, &sleeper, fills());
        let flow = OpenRouterOAuth::new(context);
        let error = flow
            .login(ScriptedInteraction::answering("   ").as_ref(), None)
            .await
            .expect_err("the input is empty");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &["emptyInput"]))
        );
        assert!(http.requests().is_empty());
    }

    let context = context(no_http(), &clock, &sleeper, scripted_random(&[], &[]));
    let flow = OpenRouterOAuth::new(context);
    assert_eq!(flow.name(), text_at(section, &["name"]));
    assert_eq!(
        flow.login_label(),
        optional_text(section, &["loginLabel"]).as_deref()
    );
    assert_eq!(
        flow.is_subscription(),
        at(section, &["isSubscription"]) == &Value::Bool(true)
    );
    let permanent = OAuthToken {
        access: "token".to_string(),
        refresh: String::new(),
        expires: dpi_ai_core::JsNumber::new(9_007_199_254_740_991.0),
        extra: dpi_ai_core::Extra::new(),
    };
    assert_eq!(
        flow.refresh(&permanent, &Signal::default())
            .await
            .expect("the refresh is a no-op"),
        permanent
    );
    let auth = flow.to_auth(&permanent).await.expect("toAuth");
    assert_eq!(
        auth.api_key.as_deref(),
        optional_text(section, &["toAuth", "apiKey"]).as_deref()
    );
}

#[tokio::test]
async fn the_radius_flow_matches_the_original() {
    let fixture = fixture();
    let section = at(&fixture, &["radius"]);
    let clock = FixedClock::new(START_MS);
    let sleeper = AdvancingSleeper::new(clock.clone());
    let device = || {
        Answer::json(&serde_json::json!({
            "device_code": "device-code",
            "user_code": "ABCD-1234",
            "verification_uri": "https://radius-ui.example/pair",
            "expires_in": 600,
            "interval": 5,
        }))
    };
    let tokens = || {
        Answer::json(&serde_json::json!({
            "access_token": "access-token",
            "refresh_token": "refresh-token",
            "expires_in": 3600,
            "scope": "gateway offline_access",
        }))
    };

    // The device method: both requests go straight to the gateway.
    {
        let http = ScriptedHttp::new(vec![device(), tokens()]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = RadiusOAuth::new(context, "Radius", "https://radius.example");
        let interaction = ScriptedInteraction::answering("device-code");
        let token = flow
            .login(interaction.as_ref(), None)
            .await
            .expect("the login completes");
        let expected = at(section, &["device"]);
        assert_prompts(&interaction.prompts(), at(expected, &["prompts"]));
        assert_device_events(&interaction.events(), at(expected, &["events"]));
        assert_eq!(
            timings(
                &serde_json::json!({"timings": expected["timings"]}),
                "timings"
            ),
            sleeper.delays()
        );
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected"]));
    }
    // The refresh is a gateway request, with no discovery.
    {
        let http = ScriptedHttp::new(vec![Answer::json(&serde_json::json!({
            "access_token": "new-access",
            "refresh_token": "new-refresh",
            "expires_in": 3600,
        }))]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = RadiusOAuth::new(context, "Radius", "https://radius.example");
        let token = flow
            .refresh(
                &OAuthToken {
                    access: "old".to_string(),
                    refresh: "old-refresh".to_string(),
                    expires: dpi_ai_core::JsNumber::new(0.0),
                    extra: dpi_ai_core::Extra::new(),
                },
                &Signal::default(),
            )
            .await
            .expect("the refresh completes");
        let expected = at(section, &["refresh"]);
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected", "value"]));
    }
    // A discovery response that carries no http(s) endpoint, and an untrusted device URI.
    for (name, answer_value) in [
        (
            "badDiscovery",
            Answer::json(&serde_json::json!({"issuer": "https://radius-ui.example"})),
        ),
        (
            "untrustedDiscovery",
            Answer::json(&serde_json::json!({"authorizationEndpoint": "file:///payload.app"})),
        ),
    ] {
        let http = ScriptedHttp::new(vec![answer_value]);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = RadiusOAuth::new(context, "Radius", "https://radius.example");
        let error = flow
            .login(ScriptedInteraction::answering("browser").as_ref(), None)
            .await
            .expect_err("the discovery is invalid");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &[name])),
            "{name}"
        );
    }
    {
        let http = ScriptedHttp::new(vec![Answer::json(&serde_json::json!({
            "device_code": "d",
            "user_code": "U",
            "verification_uri": "file:///payload.app",
            "expires_in": 600,
        }))]);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = RadiusOAuth::new(context, "Radius", "https://radius.example");
        let error = flow
            .login(ScriptedInteraction::answering("device-code").as_ref(), None)
            .await
            .expect_err("the verification URI is untrusted");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &["untrustedDeviceUri"]))
        );
    }
    // The gateway's OAuth error keeps its code and description.
    {
        let http = ScriptedHttp::new(vec![
            device(),
            response(
                400,
                r#"{"error":"invalid_grant","error_description":"code expired"}"#,
            ),
        ]);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = RadiusOAuth::new(context, "Radius", "https://radius.example");
        let error = flow
            .login(ScriptedInteraction::answering("device-code").as_ref(), None)
            .await
            .expect_err("the token request fails");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &["tokenFailure"]))
        );
    }

    // The browser method: discovery, the authorize URL, the code exchanged on the fixed callback.
    {
        let http = ScriptedHttp::new(vec![
            Answer::json(
                &serde_json::json!({"authorizationEndpoint": "https://radius.example/authorize"}),
            ),
            Answer::json(&serde_json::json!({
                "access_token": "access",
                "refresh_token": "refresh",
                "expires_in": 3600,
            })),
        ]);
        let context = context(
            http.clone(),
            &clock,
            &sleeper,
            random_fills(vec![fill_for(5)], &[ZERO_UUID]),
        );
        let flow = RadiusOAuth::new(context, "Radius", "https://radius.example");
        let interaction = ScriptedInteraction::answering("browser");
        // The browser is the host's job; the test plays it by reaching the fixed callback port.
        let state = ZERO_UUID.to_string();
        let callback = tokio::spawn(async move {
            for _ in 0..200 {
                let Ok(mut stream) = TcpStream::connect(("127.0.0.1", 1456)).await else {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                };
                let request = format!(
                    "GET /oauth/callback?code=browser-code&state={state} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
                );
                stream
                    .write_all(request.as_bytes())
                    .await
                    .expect("the request");
                let mut raw = Vec::new();
                stream.read_to_end(&mut raw).await.expect("the response");
                return String::from_utf8(raw).ok();
            }
            None
        });
        let token = flow
            .login(interaction.as_ref(), None)
            .await
            .expect("the browser login completes");
        let page = callback.await.expect("the browser task").expect("a page");
        release_port().await;
        let expected = at(section, &["browser"]);
        assert_eq!(
            interaction.auth_url().expect("an authorization URL"),
            text_at(expected, &["authUrl"])
        );
        assert!(page.starts_with("HTTP/1.1 200 OK"), "{page}");
        assert!(
            page.contains("Signed in to Radius."),
            "the page names the provider"
        );
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected"]));
    }

    let context = context(no_http(), &clock, &sleeper, scripted_random(&[], &[]));
    let flow = RadiusOAuth::new(context, "Radius", "https://radius.example");
    assert_eq!(flow.name(), text_at(section, &["name"]));
    let auth = flow
        .to_auth(&OAuthToken {
            access: "token".to_string(),
            refresh: "r".to_string(),
            expires: dpi_ai_core::JsNumber::new(0.0),
            extra: dpi_ai_core::Extra::new(),
        })
        .await
        .expect("toAuth");
    assert_eq!(
        auth.api_key.as_deref(),
        optional_text(section, &["toAuth", "apiKey"]).as_deref()
    );
}

#[tokio::test]
async fn the_xai_flow_matches_the_original() {
    let fixture = fixture();
    let section = at(&fixture, &["xai"]);
    let fresh = || {
        let clock = FixedClock::new(START_MS);
        let sleeper = AdvancingSleeper::new(clock.clone());
        (clock, sleeper)
    };
    let device = |overrides: Value| {
        let mut body = serde_json::json!({
            "device_code": "device-code",
            "user_code": "ABCD-1234",
            "verification_uri": "https://accounts.x.ai/oauth2/device",
            "expires_in": 900,
            "interval": 5,
        });
        if let Some(overrides) = overrides.as_object() {
            for (key, value) in overrides {
                body[key] = value.clone();
            }
        }
        Answer::json(&body)
    };
    let tokens = |overrides: Value| {
        let mut body = serde_json::json!({
            "access_token": "access-token",
            "refresh_token": "refresh-token",
            "expires_in": 21_600,
            "token_type": "Bearer",
        });
        if let Some(overrides) = overrides.as_object() {
            for (key, value) in overrides {
                if value.is_null() {
                    body.as_object_mut().expect("an object").remove(key);
                } else {
                    body[key] = value.clone();
                }
            }
        }
        Answer::json(&body)
    };
    let refresh = |token: &str| OAuthToken {
        refresh: token.to_string(),
        access: "old-access".to_string(),
        expires: dpi_ai_core::JsNumber::new(0.0),
        extra: dpi_ai_core::Extra::new(),
    };

    // The device grant: pending, then `slow_down` with a server interval, then the pair.
    {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![
            device(Value::Null),
            response(400, r#"{"error":"authorization_pending"}"#),
            response(400, r#"{"error":"slow_down","interval":10}"#),
            tokens(Value::Null),
        ]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = XaiOAuth::new(context);
        let interaction = ScriptedInteraction::new(Vec::new());
        let token = flow
            .login(interaction.as_ref(), None)
            .await
            .expect("the login completes");
        let expected = at(section, &["login"]);
        assert_device_events(&interaction.events(), at(expected, &["events"]));
        assert_eq!(
            timings(
                &serde_json::json!({"timings": expected["timings"]}),
                "timings"
            ),
            sleeper.delays()
        );
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected"]));
    }
    // `verification_uri_complete` wins, and `interval: 0` falls back to the default.
    {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![
            device(serde_json::json!({
                "interval": 0,
                "verification_uri_complete": "https://accounts.x.ai/oauth2/device?user_code=ABCD-1234",
            })),
            tokens(Value::Null),
        ]);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = XaiOAuth::new(context);
        let interaction = ScriptedInteraction::new(Vec::new());
        let token = flow
            .login(interaction.as_ref(), None)
            .await
            .expect("the login completes");
        let expected = at(section, &["verificationUriComplete"]);
        assert_device_events(&interaction.events(), at(expected, &["events"]));
        assert_eq!(
            timings(
                &serde_json::json!({"timings": expected["timings"]}),
                "timings"
            ),
            sleeper.delays()
        );
        assert_credential(&token, at(expected, &["expected"]));
    }
    // The verification URI rules: a non-https complete URI, a non-https URI, and a non-URL.
    for (name, answer_value) in [
        (
            "untrustedComplete",
            device(serde_json::json!({
                "verification_uri_complete": "http://accounts.x.ai/oauth2/device?user_code=ABCD-1234",
            })),
        ),
        (
            "untrustedUri",
            device(serde_json::json!({"verification_uri": "file:///etc/passwd"})),
        ),
        (
            "notAUrl",
            device(serde_json::json!({"verification_uri": "not a url"})),
        ),
    ] {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![answer_value]);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = XaiOAuth::new(context);
        let error = flow
            .login(ScriptedInteraction::new(Vec::new()).as_ref(), None)
            .await
            .expect_err("the URI is refused");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &[name])),
            "{name}"
        );
    }
    // The token poll's failures.
    for (name, status, body) in [
        ("denied", 400, r#"{"error":"access_denied"}"#),
        (
            "authorizationDenied",
            400,
            r#"{"error":"authorization_denied"}"#,
        ),
        ("expiredToken", 400, r#"{"error":"expired_token"}"#),
        (
            "deviceFailure",
            500,
            r#"{"error":"server_error","error_description":"try later"}"#,
        ),
    ] {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![
            device(serde_json::json!({"interval": 1})),
            response(status, body),
        ]);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = XaiOAuth::new(context);
        let error = flow
            .login(ScriptedInteraction::new(Vec::new()).as_ref(), None)
            .await
            .expect_err("the poll fails");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &[name])),
            "{name}"
        );
    }
    // The refresh: rotated, unrotated (the token is kept), a missing lifetime, and an upstream error.
    for (name, answer_value) in [
        (
            "refreshRotated",
            tokens(
                serde_json::json!({"access_token": "new-access", "refresh_token": "new-refresh"}),
            ),
        ),
        (
            "refreshUnrotated",
            tokens(serde_json::json!({"access_token": "newer-access", "refresh_token": null})),
        ),
        (
            "refreshWithoutExpiry",
            tokens(serde_json::json!({"expires_in": null})),
        ),
    ] {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![answer_value]);
        let context = context(http.clone(), &clock, &sleeper, scripted_random(&[], &[]));
        let flow = XaiOAuth::new(context);
        let token = flow
            .refresh(&refresh("old-refresh"), &Signal::default())
            .await
            .expect("the refresh completes");
        let expected = at(section, &[name]);
        assert_requests(&http.requests(), at(expected, &["requests"]));
        assert_credential(&token, at(expected, &["expected", "value"]));
    }
    {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![tokens(serde_json::json!({"access_token": null}))]);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = XaiOAuth::new(context);
        let error = flow
            .refresh(&refresh("old-refresh"), &Signal::default())
            .await
            .expect_err("the field is missing");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &["refreshMissingAccess"]))
        );
    }
    {
        let (clock, sleeper) = fresh();
        let http = ScriptedHttp::new(vec![response(
            400,
            r#"{"error":"invalid_grant","error_description":"refresh token revoked"}"#,
        )]);
        let context = context(http, &clock, &sleeper, scripted_random(&[], &[]));
        let flow = XaiOAuth::new(context);
        let error = flow
            .refresh(&refresh("old-refresh"), &Signal::default())
            .await
            .expect_err("the refresh fails");
        assert_eq!(
            error_message(&error),
            fixture_error(at(section, &["refreshError"]))
        );
    }

    let (clock, sleeper) = fresh();
    let context = context(no_http(), &clock, &sleeper, scripted_random(&[], &[]));
    let flow = XaiOAuth::new(context);
    assert_eq!(flow.name(), text_at(section, &["name"]));
    assert_eq!(
        flow.login_label(),
        optional_text(section, &["loginLabel"]).as_deref()
    );
    assert!(flow.is_subscription());
    let auth = flow
        .to_auth(&OAuthToken {
            access: "token".to_string(),
            refresh: "r".to_string(),
            expires: dpi_ai_core::JsNumber::new(0.0),
            extra: dpi_ai_core::Extra::new(),
        })
        .await
        .expect("toAuth");
    assert_eq!(
        auth.api_key.as_deref(),
        optional_text(section, &["toAuth", "apiKey"]).as_deref()
    );
}

/// Every flow's identity, as `load.ts` exposes it: the name, the subscription flag, the selector
/// label and the request auth each derives.
#[tokio::test]
async fn every_flow_reports_the_original_identity() {
    let fixture = fixture();
    let flows = at(&fixture, &["flows"]);
    let context = OAuthContext::new(Arc::new(NoHttp));
    let clock = FixedClock::new(START_MS);
    // The token each flow's `toAuth` was recorded for.
    let token_for = |access: &str| OAuthToken {
        access: access.to_string(),
        refresh: "r".to_string(),
        expires: dpi_ai_core::JsNumber::new(0.0),
        extra: dpi_ai_core::Extra::new(),
    };
    let cases: Vec<(&str, &str, Arc<dyn OAuthAuth>)> = vec![
        (
            "anthropic",
            "token",
            Arc::new(AnthropicOAuth::new(
                context.clone().with_clock(clock.clock()),
            )),
        ),
        (
            "openaiCodex",
            "token",
            Arc::new(OpenAICodexOAuth::new(
                context.clone().with_clock(clock.clock()),
            )),
        ),
        (
            "openaiChatGpt",
            "token",
            Arc::new(OpenAIChatGPTOAuth::new(
                context.clone().with_clock(clock.clock()),
            )),
        ),
        (
            "githubCopilot",
            "tid=abc;exp=123;proxy-ep=proxy.enterprise.example;rest",
            Arc::new(GitHubCopilotOAuth::new(
                context.clone().with_clock(clock.clock()),
                Vec::new(),
            )),
        ),
        (
            "kimiCoding",
            "token",
            Arc::new(KimiCodingOAuth::new(
                context.clone().with_clock(clock.clock()),
            )),
        ),
        (
            "meta",
            "LLM|key",
            Arc::new(MetaOAuth::new(context.clone().with_clock(clock.clock()))),
        ),
        (
            "openrouter",
            "token",
            Arc::new(OpenRouterOAuth::new(
                context.clone().with_clock(clock.clock()),
            )),
        ),
        (
            "xai",
            "token",
            Arc::new(XaiOAuth::new(context.clone().with_clock(clock.clock()))),
        ),
        (
            "radius",
            "token",
            Arc::new(RadiusOAuth::new(
                context.clone().with_clock(clock.clock()),
                "Radius",
                "https://radius.example",
            )),
        ),
    ];
    for (name, access, flow) in cases {
        let expected = at(flows, &[name]);
        assert_eq!(flow.name(), text_at(expected, &["name"]), "{name} name");
        if let Some(is_subscription) = expected.get("isSubscription") {
            assert_eq!(
                flow.is_subscription(),
                is_subscription.as_bool().expect("a bool"),
                "{name} subscription"
            );
        }
        if let Some(login_label) = expected.get("loginLabel") {
            assert_eq!(
                flow.login_label(),
                login_label.as_str(),
                "{name} selector label"
            );
        }
        let auth = flow.to_auth(&token_for(access)).await.expect("toAuth");
        if let Some(api_key) = nested_text(expected, &["toAuth", "apiKey"]) {
            assert_eq!(
                auth.api_key.as_deref(),
                Some(api_key.as_str()),
                "{name} api key"
            );
        }
        if let Some(base_url) = nested_text(expected, &["toAuth", "baseUrl"]) {
            assert_eq!(
                auth.base_url.as_deref(),
                Some(base_url.as_str()),
                "{name} base url"
            );
        }
        if let Some(header) = nested_text(expected, &["toAuth", "headers", "Authorization"]) {
            assert_eq!(
                auth.headers
                    .as_ref()
                    .and_then(|headers| headers.get("Authorization"))
                    .map(|value| value.as_deref().unwrap_or_default()),
                Some(header.as_str()),
                "{name} header"
            );
        }
    }
}

/// A client that refuses every request, for the identity test.
struct NoHttp;

#[async_trait]
impl HttpClient for NoHttp {
    async fn send(&self, _request: HttpRequest) -> Result<HttpResponse, HttpError> {
        Err(HttpError::Transport("no request expected".to_string()))
    }
}
