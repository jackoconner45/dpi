// The llama.cpp classifier end to end, against a scripted `llama-server`.
//
// The request sequence, bodies and result were recorded by running
// `api/llama-cpp-classify.ts` against a scripted `fetch`, for a two-label choice question:
//
//   POST https://h/tokenize        {"model":"llama","content":"\n","add_special":false,"parse_special":false}
//   POST https://h/tokenize        {"model":"llama","content":"\nA",…}
//   POST https://h/tokenize        {"model":"llama","content":"\n",…}
//   POST https://h/tokenize        {"model":"llama","content":"\nB",…}
//   POST https://h/apply-template  {"model":"llama","messages":[{system…},{user…}],
//                                   "chat_template_kwargs":{"enable_thinking":false}}
//   POST https://h/completion      {"model":"llama","prompt":"P<|reply|>","n_predict":1,
//                                   "n_probs":256,"post_sampling_probs":false,
//                                   "cache_prompt":true,"temperature":0}
//
// Result: choice `good`, probabilities `{good: 0.75, bad: 0.25}`, confidence 0.5.
//
// Note the base URL is `https://h/v1`, and every request goes to `https://h/...`: the `/v1` suffix is
// stripped, because these are llama-server's own endpoints rather than the OpenAI-compatible ones.

use std::sync::{Arc, Mutex};

use dpi_ai::headers::Headers;
use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai::llama_cpp_classify::{ClassifyRequest, classify};
use dpi_ai_core::json::JsonValue;
use dpi_ai_core::{
    ClassifierAnswer, ClassifierContext, ClassifierModel, ClassifierStopReason, DpiDecisionOptions,
    RequestHooks,
};
use tokio::sync::mpsc;

const MODEL: &str = r#"{"type":"classifier","id":"llama","name":"L","api":"llama-cpp-classify",
    "provider":"llamacpp","baseUrl":"https://h/v1","input":["text"],
    "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
    "contextWindow":8000}"#;

const CONTEXT: &str = r#"{"state":{"text":"hi"},"questions":{"s":{"type":"choice",
    "instructions":"pick","criteria":{"good":"n","bad":"m"}}}}"#;

/// A server that answers the three endpoints from fixed tables and records every request.
struct Server {
    sent: Arc<Mutex<Vec<HttpRequest>>>,
    /// `content` -> token ids, as `/tokenize` would return for this vocabulary.
    tokens: Vec<(&'static str, Vec<f64>)>,
    prompt: String,
    /// `(token id, logprob)` pairs from `/completion`.
    logprobs: Vec<(f64, f64)>,
}

#[async_trait::async_trait]
impl HttpClient for Server {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.sent
            .lock()
            .expect("not poisoned")
            .push(request.clone());
        let path = request
            .url
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string();
        let body = JsonValue::parse(&request.body).expect("the body parses");
        let reply = match path.as_str() {
            "tokenize" => {
                let content = body
                    .get("content")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                let ids = self
                    .tokens
                    .iter()
                    .find(|(known, _)| *known == content)
                    .map(|(_, ids)| ids.clone())
                    .unwrap_or_else(|| vec![99.0]);
                let tokens: Vec<String> = ids
                    .iter()
                    .map(|id| format!("{{\"id\":{}}}", *id as i64))
                    .collect();
                format!("{{\"tokens\":[{}]}}", tokens.join(","))
            }
            "apply-template" => {
                format!(
                    "{{\"prompt\":{}}}",
                    JsonValue::from(self.prompt.clone()).to_json_text()
                )
            }
            _ => {
                let entries: Vec<String> = self
                    .logprobs
                    .iter()
                    .map(|(id, logprob)| {
                        format!("{{\"id\":{},\"logprob\":{}}}", *id as i64, logprob)
                    })
                    .collect();
                format!(
                    "{{\"completion_probabilities\":[{{\"top_logprobs\":[{}]}}]}}",
                    entries.join(",")
                )
            }
        };
        let (sender, receiver) = mpsc::channel(1);
        tokio::spawn(async move {
            let _ = sender.send(Ok(reply.into_bytes())).await;
        });
        Ok(HttpResponse {
            status: 200,
            status_text: String::new(),
            headers: Headers::new(),
            body: BodyStream::from(receiver),
        })
    }
}

/// The requests and result the original produced, recorded under `node --conditions=source`.
fn fixture() -> serde_json::Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/llama_cpp_classify_call.json"
    );
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture: {error}"))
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

fn server() -> (Arc<Mutex<Vec<HttpRequest>>>, Arc<dyn HttpClient>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let server: Arc<dyn HttpClient> = Arc::new(Server {
        sent: Arc::clone(&sent),
        // The measured vocabulary: a newline is 10, `A` after a newline is 32, `B` after a newline
        // is 33.
        tokens: vec![
            ("\n", vec![10.0]),
            ("\nA", vec![10.0, 32.0]),
            ("\nB", vec![10.0, 33.0]),
        ],
        prompt: "P<|reply|>".to_string(),
        logprobs: vec![(32.0, 0.75_f64.ln()), (33.0, 0.25_f64.ln()), (10.0, -0.1)],
    });
    (sent, server)
}

async fn run() -> (dpi_ai_core::ClassifierResult, Vec<HttpRequest>) {
    let (sent, http) = server();
    let request = ClassifyRequest {
        http,
        hooks: RequestHooks::default(),
        runtime: None,
        timestamp: 1700000000000.0,
    };
    let result = classify(&model(), &context(), Some(&options()), &request).await;
    let requests = sent.lock().expect("not poisoned").clone();
    (result, requests)
}

#[tokio::test]
async fn the_answer_matches_the_recorded_one() {
    let (result, _) = run().await;
    assert_eq!(result.stop_reason, ClassifierStopReason::Stop);
    assert!(result.usage.is_none(), "this adapter reports no usage");
    let Some(ClassifierAnswer::Choice(answer)) = result.answers.get("s") else {
        panic!("a choice answer");
    };
    assert_eq!(answer.choice, "good");
    let good = answer.probabilities.get("good").map(|value| value.get());
    let bad = answer.probabilities.get("bad").map(|value| value.get());
    assert!((good.unwrap_or_default() - 0.75).abs() < 1e-12, "{good:?}");
    assert!((bad.unwrap_or_default() - 0.25).abs() < 1e-12, "{bad:?}");
    assert!(
        (answer.confidence.get() - 0.5).abs() < 1e-12,
        "confidence {}",
        answer.confidence.get()
    );
}

#[tokio::test]
async fn the_request_sequence_and_bodies_are_the_recorded_ones() {
    let (_, requests) = run().await;
    let urls: Vec<&str> = requests
        .iter()
        .map(|request| request.url.as_str())
        .collect();
    assert_eq!(
        urls,
        vec![
            "https://h/tokenize",
            "https://h/tokenize",
            "https://h/tokenize",
            "https://h/tokenize",
            "https://h/apply-template",
            "https://h/completion",
        ],
        "the /v1 suffix is stripped and labels are tokenized after a newline"
    );

    let contents: Vec<String> = requests[..4]
        .iter()
        .map(|request| {
            JsonValue::parse(&request.body)
                .expect("parses")
                .get("content")
                .and_then(JsonValue::as_str)
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(contents, vec!["\n", "\nA", "\n", "\nB"]);

    // Compared against the recorded bodies rather than hand-escaped literals: transcribing JSON
    // escapes by hand got them wrong twice, and the fixture is what the original actually sent.
    let recorded = fixture();
    assert_eq!(
        requests[4].body,
        recorded["requests"][4]["body"].as_str().expect("a body")
    );
    assert_eq!(
        requests[5].body,
        recorded["requests"][5]["body"].as_str().expect("a body")
    );
    assert_eq!(
        requests[4].url,
        recorded["requests"][4]["url"].as_str().expect("a url")
    );
}

#[tokio::test]
async fn a_prompt_left_open_for_reasoning_gets_closed() {
    // Measured: a template that always opens a reasoning block is closed at once, so the next token
    // is the answer rather than a reasoning token.
    let sent = Arc::new(Mutex::new(Vec::new()));
    let server: Arc<dyn HttpClient> = Arc::new(Server {
        sent: Arc::clone(&sent),
        tokens: vec![
            ("\n", vec![10.0]),
            ("\nYes", vec![10.0, 20.0]),
            ("\nNo", vec![10.0, 21.0]),
        ],
        prompt: "P<think>".to_string(),
        logprobs: vec![(20.0, 0.9_f64.ln()), (21.0, 0.1_f64.ln())],
    });
    let request = ClassifyRequest {
        http: server,
        hooks: RequestHooks::default(),
        runtime: None,
        timestamp: 1700000000000.0,
    };
    let context: ClassifierContext = serde_json::from_str(
        r#"{"state":{},"questions":{"p":{"type":"bool","instructions":"i",
            "criteria":{"true":"t","false":"f"}}}}"#,
    )
    .expect("parses");
    let result = classify(&model(), &context, Some(&options()), &request).await;
    assert_eq!(result.stop_reason, ClassifierStopReason::Stop);
    let requests = sent.lock().expect("not poisoned").clone();
    let completion = requests.last().expect("a completion");
    assert!(
        completion.body.contains(r#""prompt":"P<think></think>""#),
        "the reasoning block is closed: {}",
        completion.body
    );
}

#[tokio::test]
async fn a_label_missing_from_even_the_deepest_readout_is_reported() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let server: Arc<dyn HttpClient> = Arc::new(Server {
        sent: Arc::clone(&sent),
        tokens: vec![
            ("\n", vec![10.0]),
            ("\nA", vec![10.0, 32.0]),
            ("\nB", vec![10.0, 33.0]),
        ],
        prompt: "P".to_string(),
        // `B`'s token 33 never appears.
        logprobs: vec![(32.0, 0.75_f64.ln())],
    });
    let request = ClassifyRequest {
        http: server,
        hooks: RequestHooks::default(),
        runtime: None,
        timestamp: 1700000000000.0,
    };
    let result = classify(&model(), &context(), Some(&options()), &request).await;
    assert_eq!(result.stop_reason, ClassifierStopReason::Error);
    assert_eq!(
        result.error_message.as_deref(),
        Some("llama.cpp did not rank labels B for s within the top 32768 tokens")
    );
    let requests = sent.lock().expect("not poisoned").clone();
    let depths: Vec<String> = requests
        .iter()
        .filter(|request| request.url.ends_with("/completion"))
        .map(|request| {
            JsonValue::parse(&request.body)
                .expect("parses")
                .get("n_probs")
                .and_then(JsonValue::as_number)
                .map(|depth| depth.get().to_string())
                .unwrap_or_default()
        })
        .collect();
    assert_eq!(
        depths,
        vec!["256", "4096", "32768"],
        "the readout deepens through the escalation before giving up"
    );
}
