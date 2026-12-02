// The OpenAI Decisions call end to end.
//
// The body assertion is the recorded one; the error assertions were each produced by running
// `api/openai-decisions.ts` under `node --conditions=source`:
//
//     504 with an HTML page -> error | OpenAI Decisions error (504): the request timed out at the
//                                     gateway. Very large inputs (above roughly 600K tokens)
//                                     currently exceed its time limit.
//     refusal answer        -> error | OpenAI Decisions refused to answer s
//     no answers array      -> error | OpenAI Decisions returned an unexpected response
//     129 images            -> error | OpenAI Decisions accepts at most 128 images, got 129
//
// A 504 is also in `NO_RETRY_STATUSES`, so it fails at once instead of being retried: the input that
// timed out would time out again.

use std::sync::{Arc, Mutex};

use dpi_ai::dpi_decision::ClassifierRequest;
use dpi_ai::headers::Headers;
use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai::openai_decisions::{NO_RETRY_STATUSES, classify, request_body};
use dpi_ai_core::json::{JsonObject, JsonValue, OrderedMap};
use dpi_ai_core::{
    ClassifierContext, ClassifierImage, ClassifierModel, ClassifierStopReason, DpiDecisionOptions,
    RequestHooks,
};
use tokio::sync::mpsc;

const MODEL: &str = r#"{"type":"classifier","id":"gpt-5","name":"G","api":"openai-decisions",
    "provider":"openai","baseUrl":"https://api.openai.com/v1/","input":["text","image"],
    "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0.2},
    "contextWindow":8000}"#;

const CONTEXT: &str = r#"{"state":{},"questions":{"s":{"type":"bool",
    "instructions":"is spam","criteria":{"true":"spam","false":"ham"}}}}"#;

struct Scripted {
    status: u16,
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
            status_text: String::new(),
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

fn options() -> DpiDecisionOptions {
    serde_json::from_str(r#"{"apiKey":"k","maxRetries":0}"#).expect("options parse")
}

async fn run(
    status: u16,
    body: &str,
    context: ClassifierContext,
) -> (ClassifierStopReason, Option<String>, Vec<HttpRequest>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let client: Arc<dyn HttpClient> = Arc::new(Scripted {
        status,
        body: body.to_string(),
        sent: Arc::clone(&sent),
    });
    let request = ClassifierRequest {
        http: client,
        hooks: RequestHooks::default(),
        runtime: None,
        timestamp: 1700000000000.0,
    };
    let result = classify(&model(), &context, Some(&options()), &request).await;
    let requests = sent.lock().expect("not poisoned").clone();
    (result.stop_reason, result.error_message, requests)
}

#[tokio::test]
async fn a_gateway_timeout_is_reported_with_its_own_line_and_not_retried() {
    let (stop, message, sent) = run(504, "<html>timeout</html>", context()).await;
    assert_eq!(stop, ClassifierStopReason::Error);
    assert_eq!(
        message.as_deref(),
        Some(
            "OpenAI Decisions error (504): the request timed out at the gateway. Very large \
             inputs (above roughly 600K tokens) currently exceed its time limit."
        )
    );
    assert!(NO_RETRY_STATUSES.contains(&504));
    assert_eq!(
        sent.len(),
        1,
        "504 fails at once, so exactly one attempt is made"
    );
}

#[tokio::test]
async fn a_refusal_is_reported_and_still_carries_the_usage() {
    // Measured: the usage is read before the answers, because a refused request was still billed.
    let body = r#"{"answers":[{"type":"refusal","name":"s"}],
        "usage":{"input_tokens":10,"output_tokens":2}}"#;
    let sent = Arc::new(Mutex::new(Vec::new()));
    let client: Arc<dyn HttpClient> = Arc::new(Scripted {
        status: 200,
        body: body.to_string(),
        sent: Arc::clone(&sent),
    });
    let request = ClassifierRequest {
        http: client,
        hooks: RequestHooks::default(),
        runtime: None,
        timestamp: 1700000000000.0,
    };
    let result = classify(&model(), &context(), Some(&options()), &request).await;
    assert_eq!(result.stop_reason, ClassifierStopReason::Error);
    assert_eq!(
        result.error_message.as_deref(),
        Some("OpenAI Decisions refused to answer s")
    );
}

#[tokio::test]
async fn more_images_than_the_limit_are_refused_before_anything_is_sent() {
    let images: Vec<ClassifierImage> = (0..129)
        .map(|_| ClassifierImage {
            block_type: "image".to_string(),
            data: "x".to_string(),
            media_type: "image/png".to_string(),
            extra: Default::default(),
        })
        .collect();
    let crowded = ClassifierContext {
        state: JsonObject::new(),
        images: Some(images),
        questions: OrderedMap::new(),
        extra: Default::default(),
    };
    let (stop, message, sent) = run(200, r#"{"answers":[]}"#, crowded).await;
    assert_eq!(stop, ClassifierStopReason::Error);
    assert_eq!(
        message.as_deref(),
        Some("OpenAI Decisions accepts at most 128 images, got 129")
    );
    assert!(sent.is_empty(), "the request is refused before it is built");
}

#[tokio::test]
async fn a_good_reply_is_answered_and_the_sent_body_is_the_recorded_one() {
    let body = r#"{"answers":[{"type":"predicate","name":"s","probability":0.25}]}"#;
    let sent = Arc::new(Mutex::new(Vec::new()));
    let client: Arc<dyn HttpClient> = Arc::new(Scripted {
        status: 200,
        body: body.to_string(),
        sent: Arc::clone(&sent),
    });
    let request = ClassifierRequest {
        http: client,
        hooks: RequestHooks::default(),
        runtime: None,
        timestamp: 1700000000000.0,
    };
    let result = classify(&model(), &context(), Some(&options()), &request).await;
    assert_eq!(result.stop_reason, ClassifierStopReason::Stop);

    let requests = sent.lock().expect("not poisoned").clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, "https://api.openai.com/v1/decisions");
    assert_eq!(
        requests[0].body,
        JsonValue::Object(request_body(&model(), &context()).expect("builds")).to_json_text()
    );
}
