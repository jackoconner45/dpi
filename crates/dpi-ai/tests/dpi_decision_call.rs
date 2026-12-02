// The pi-decision call end to end, against messages measured from the original.
//
// Each case below was produced by running `api/pi-decision.ts` against a scripted `fetch` and
// recording `stopReason` and `errorMessage`. The port must produce the same pair, because a caller
// logs that message and a change to it is a change to what a user sees.
//
// Measured:
//
//     {"error":{"message":"bad input"}}, 400  -> error | dpi Decision error (400): {"error":{"message":"bad input"}}
//     "upstream down", 503                    -> error | dpi Decision error (503): upstream down
//     "", 429                                 -> error | dpi Decision error (429): dpi Decision returned 429
//     no api key                              -> error | No API key for provider: dpi
//     unknown choice in the reply             -> error | dpi Decision returned unknown choice "nope" for s
//
// A `200` with a good answer set is the success case, and its body is compared too.

use std::sync::{Arc, Mutex};

use dpi_ai::dpi_decision::{ClassifierRequest, classify};
use dpi_ai::headers::Headers;
use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai_core::{
    ClassifierContext, ClassifierModel, ClassifierStopReason, DpiDecisionOptions, RequestHooks,
};
use tokio::sync::mpsc;

const MODEL: &str = r#"{"type":"classifier","id":"cls-1","name":"C","api":"pi-decision",
    "provider":"dpi","baseUrl":"https://gw.example/v1/","input":["text"],
    "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0.2},
    "contextWindow":8000}"#;

const CONTEXT: &str = r#"{"state":{},"questions":{"s":{"type":"bool",
    "instructions":"i","criteria":{"true":"t","false":"f"}}}}"#;

/// Answers a scripted status and body, recording what was sent.
struct Scripted {
    status: u16,
    status_text: &'static str,
    body: String,
    sent: Arc<Mutex<Vec<HttpRequest>>>,
}

#[async_trait::async_trait]
impl HttpClient for Scripted {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.sent.lock().expect("not poisoned").push(request);
        let (sender, receiver) = mpsc::channel(1);
        let body = self.body.clone();
        tokio::spawn(async move {
            let _ = sender.send(Ok(body.into_bytes())).await;
        });
        Ok(HttpResponse {
            status: self.status,
            status_text: self.status_text.to_string(),
            headers: Headers::new(),
            body: BodyStream::from(receiver),
        })
    }
}

fn model() -> ClassifierModel {
    serde_json::from_str(MODEL).expect("model parses")
}

fn context() -> ClassifierContext {
    serde_json::from_str(CONTEXT).expect("context parses")
}

fn options(api_key: Option<&str>) -> DpiDecisionOptions {
    let text = match api_key {
        Some(key) => format!(r#"{{"apiKey":"{key}","maxRetries":0}}"#),
        None => r#"{"maxRetries":0}"#.to_string(),
    };
    serde_json::from_str(&text).expect("options parse")
}

async fn run(
    status: u16,
    status_text: &'static str,
    body: &str,
    api_key: Option<&str>,
) -> (ClassifierStopReason, Option<String>, Vec<HttpRequest>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let client = Arc::new(Scripted {
        status,
        status_text,
        body: body.to_string(),
        sent: Arc::clone(&sent),
    });
    let request = ClassifierRequest {
        http: client as Arc<dyn HttpClient>,
        hooks: RequestHooks::default(),
        runtime: None,
        timestamp: 1700000000000.0,
    };
    let result = classify(&model(), &context(), Some(&options(api_key)), &request).await;
    let requests = sent.lock().expect("not poisoned").clone();
    (result.stop_reason, result.error_message, requests)
}

#[tokio::test]
async fn a_json_error_body_is_reported_with_its_status_and_bytes() {
    let (stop, message, _) = run(
        400,
        "Bad Request",
        r#"{"error":{"message":"bad input"}}"#,
        Some("k"),
    )
    .await;
    assert_eq!(stop, ClassifierStopReason::Error);
    assert_eq!(
        message.as_deref(),
        Some(r#"dpi Decision error (400): {"error":{"message":"bad input"}}"#)
    );
}

#[tokio::test]
async fn a_plain_text_body_is_reported_verbatim() {
    let (stop, message, _) = run(503, "Too Many Requests", "upstream down", Some("k")).await;
    assert_eq!(stop, ClassifierStopReason::Error);
    assert_eq!(
        message.as_deref(),
        Some("dpi Decision error (503): upstream down")
    );
}

#[tokio::test]
async fn an_empty_body_falls_back_to_the_adapters_own_line() {
    let (stop, message, _) = run(429, "Too Many Requests", "", Some("k")).await;
    assert_eq!(stop, ClassifierStopReason::Error);
    assert_eq!(
        message.as_deref(),
        Some("dpi Decision error (429): dpi Decision returned 429")
    );
}

#[tokio::test]
async fn a_missing_key_is_reported_before_anything_is_sent() {
    let (stop, message, sent) = run(200, "OK", "{}", None).await;
    assert_eq!(stop, ClassifierStopReason::Error);
    assert_eq!(message.as_deref(), Some("No API key for provider: dpi"));
    assert!(sent.is_empty(), "nothing reaches the wire");
}

#[tokio::test]
async fn a_reply_without_status_text_lines_carries_the_adapters_own_message() {
    // Measured: the original's `httpError` message is `${label} returned ${status}`, and with an
    // empty body that is the whole report - the HTTP status text never appears.
    let (stop, message, _) = run(500, "Internal Server Error", "", Some("k")).await;
    assert_eq!(stop, ClassifierStopReason::Error);
    assert_eq!(
        message.as_deref(),
        Some("dpi Decision error (500): dpi Decision returned 500")
    );
}

#[tokio::test]
async fn a_reply_answer_that_does_not_match_the_question_is_refused() {
    // The question is `bool`; a `choice` answer is the wrong tag, so the whole call fails.
    let body =
        r#"{"answers":{"s":{"type":"choice","choice":"x","probabilities":{},"confidence":0.5}}}"#;
    let (stop, message, _) = run(200, "OK", body, Some("k")).await;
    assert_eq!(stop, ClassifierStopReason::Error);
    assert_eq!(
        message.as_deref(),
        Some("dpi Decision did not return a bool answer for s")
    );
}

#[tokio::test]
async fn a_good_reply_is_answered_and_the_body_is_the_measured_one() {
    let body = r#"{"answers":{"s":{"type":"bool","probability":0.3}},
        "usage":{"input":10,"output":5,"totalTokens":15},"responseId":"resp-1"}"#;
    let sent = Arc::new(Mutex::new(Vec::new()));
    let client = Arc::new(Scripted {
        status: 200,
        status_text: "OK",
        body: body.to_string(),
        sent: Arc::clone(&sent),
    });
    let request = ClassifierRequest {
        http: client as Arc<dyn HttpClient>,
        hooks: RequestHooks::default(),
        runtime: None,
        timestamp: 1700000000000.0,
    };
    let result = classify(&model(), &context(), Some(&options(Some("k"))), &request).await;
    assert_eq!(result.stop_reason, ClassifierStopReason::Stop);
    assert_eq!(result.response_id.as_deref(), Some("resp-1"));
    assert!(result.usage.is_some(), "the reported counts survive");

    let requests = sent.lock().expect("not poisoned").clone();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.url, "https://gw.example/v1/decision");
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("Bearer k")
    );
    assert_eq!(
        request.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    // No session id was given, so `options` is absent rather than null.
    assert_eq!(
        request.body,
        concat!(
            r#"{"model":"cls-1","context":{"state":{},"questions":{"s":{"type":"bool","#,
            r#""instructions":"i","criteria":{"true":"t","false":"f"}}}}}"#
        )
    );
}
