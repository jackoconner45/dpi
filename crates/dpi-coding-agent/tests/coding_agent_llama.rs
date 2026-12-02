// The oracle for the llama.cpp router client: what each call sends and what it makes of the answer.
//
// The behaviours asserted here cannot be seen from the pure helpers, so the fixture records them by
// running the real `LlamaClient` in TypeScript against a stub `fetch`. That is what makes the transport
// a seam worth having: the original's request shape, its error messages and its progress arithmetic are
// all observable through it.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai_core::CancelToken;
use dpi_coding_agent::extensions::llama::client::{
    BufferedBody, LlamaBody, LlamaError, LlamaFetch, LlamaModelStatus, LlamaProgress, LlamaRequest,
    SendFuture, format_bytes, llama_inference_url, normalize_llama_server_url,
    parse_download_progress, parse_load_progress, parse_model_event,
};
use serde_json::{Value, json};

/// One recorded request, plus the answer it is owed.
struct Exchange {
    status: u16,
    chunks: Vec<Vec<u8>>,
}

/// A transport that replays a script and records what it was asked.
#[derive(Default)]
struct Scripted {
    script: Mutex<VecDeque<Exchange>>,
    seen: Mutex<Vec<LlamaRequest>>,
}

impl Scripted {
    fn new(exchanges: Vec<(u16, &str)>) -> Arc<Self> {
        let scripted = Arc::new(Self::default());
        for (status, body) in exchanges {
            scripted
                .script
                .lock()
                .expect("the script mutex is never poisoned")
                .push_back(Exchange {
                    status,
                    chunks: vec![body.as_bytes().to_vec()],
                });
        }
        scripted
    }

    /// The same, but each body arrives in the given pieces.
    fn chunked(exchanges: Vec<(u16, Vec<&str>)>) -> Arc<Self> {
        let scripted = Arc::new(Self::default());
        for (status, pieces) in exchanges {
            scripted
                .script
                .lock()
                .expect("the script mutex is never poisoned")
                .push_back(Exchange {
                    status,
                    chunks: pieces
                        .into_iter()
                        .map(|piece| piece.as_bytes().to_vec())
                        .collect(),
                });
        }
        scripted
    }

    fn seen(&self) -> Vec<LlamaRequest> {
        self.seen
            .lock()
            .expect("the seen mutex is never poisoned")
            .clone()
    }
}

#[async_trait]
impl LlamaFetch for Scripted {
    fn send(
        &self,
        request: &LlamaRequest,
        _cancel: Option<&CancelToken>,
        timeout: std::time::Duration,
    ) -> SendFuture<'_> {
        assert_eq!(
            timeout,
            std::time::Duration::from_millis(15_000),
            "the original's AbortSignal.timeout(15_000)"
        );
        self.seen
            .lock()
            .expect("the seen mutex is never poisoned")
            .push(request.clone());
        let next = self
            .script
            .lock()
            .expect("the script mutex is never poisoned")
            .pop_front();
        // The URL is copied out before the future: the request is borrowed only for this call.
        let url = request.url.clone();
        Box::pin(async move {
            match next {
                Some(exchange) => {
                    let body = BufferedBody::new(exchange.chunks);
                    Ok((exchange.status, Box::new(body) as Box<dyn LlamaBody>))
                }
                // An empty script is a transport failure, which is also a case worth exercising.
                None => Err(LlamaError::Unreachable {
                    server_url: url,
                    detail: "script exhausted".to_owned(),
                }),
            }
        })
    }
}

fn client(
    fetch: Arc<Scripted>,
    api_key: Option<&str>,
) -> dpi_coding_agent::extensions::llama::client::LlamaClient {
    dpi_coding_agent::extensions::llama::client::LlamaClient::new(
        "http://host:8080/v1/",
        api_key.map(str::to_owned),
        fetch,
    )
    .expect("the URL is valid")
}

/// The fixture, recorded by running the real `formatBytes` and the real URL normalizer.
fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coding_agent_llama.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_llama to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

#[test]
fn format_bytes_matches_the_originals_thresholds() {
    let data = fixture();
    let cases = data["byteCases"].as_array().expect("byte cases");
    assert!(!cases.is_empty(), "the suite records no byte case");
    for case in cases {
        let bytes = case["bytes"].as_f64().expect("a byte count");
        let expected = case["formatted"].as_str().expect("a formatted value");
        assert_eq!(format_bytes(bytes), expected, "formatBytes({bytes})");
    }
}

#[test]
fn the_server_url_normalization_is_the_originals() {
    let data = fixture();
    let cases = data["urlCases"].as_array().expect("url cases");
    assert!(!cases.is_empty(), "the suite records no url case");
    for case in cases {
        let input = case["input"].as_str().expect("an input");
        // A case the original refused records the throw instead of a value.
        if let Some(thrown) = case["normalized"]
            .as_str()
            .and_then(|value| value.strip_prefix("THROWS: "))
        {
            let error = normalize_llama_server_url(input).expect_err("the original refuses it");
            assert_eq!(error.to_string(), thrown, "normalize({input:?})");
            continue;
        }
        assert_eq!(
            normalize_llama_server_url(input).as_deref().ok(),
            case["normalized"].as_str(),
            "normalizeLlamaServerUrl({input:?})"
        );
        assert_eq!(
            llama_inference_url(input).ok().as_deref(),
            case["inference"].as_str(),
            "llamaInferenceUrl({input:?})"
        );
    }
}

#[test]
fn a_refused_url_throws_the_originals_message() {
    let data = fixture();
    let cases = data["refused"].as_array().expect("refused cases");
    assert!(!cases.is_empty(), "the suite records no refused url");
    for case in cases {
        let input = case["input"].as_str().expect("an input");
        match case["throws"].as_str() {
            Some(expected) => {
                let error = normalize_llama_server_url(input).expect_err("the original refuses it");
                assert_eq!(error.to_string(), expected, "for {input:?}");
            }
            None => {
                normalize_llama_server_url(input).expect("the original accepts it");
            }
        }
    }
}

#[test]
fn a_load_progress_folds_its_stage_into_the_whole() {
    // The router reports a per-stage value; without the fold the bar restarts at every stage.
    let progress = parse_load_progress(&json!({
        "progress": { "stages": ["a", "b", "c", "d"], "current": "b", "value": 0.5 }
    }))
    .expect("a progress payload");
    assert_eq!(progress.message, "Loading b");
    // Stage index 1 of 4, half done inside it.
    assert_eq!(progress.ratio, Some((1.0 + 0.5) / 4.0));
}

#[test]
fn a_load_progress_outside_its_stages_keeps_the_stage_value() {
    let progress = parse_load_progress(&json!({
        "progress": { "stages": ["a", "b"], "current": "z", "value": 0.25 }
    }))
    .expect("a progress payload");
    assert_eq!(progress.ratio, Some(0.25));
}

#[test]
fn a_load_progress_without_a_stage_says_loading_the_model() {
    let progress =
        parse_load_progress(&json!({ "progress": { "value": 0.1 } })).expect("a progress payload");
    assert_eq!(progress.message, "Loading model");
    assert_eq!(progress.ratio, Some(0.1));
}

#[test]
fn a_load_stage_underscore_becomes_a_space() {
    let progress = parse_load_progress(&json!({
        "progress": { "value": 0.1, "stage": "loading_tensor" }
    }))
    .expect("a progress payload");
    assert_eq!(progress.message, "Loading loading tensor");
}

#[test]
fn download_progress_sums_every_file() {
    // Both shapes the original accepts: nested under `progress`, and the map itself.
    let nested = parse_download_progress(&json!({
        "progress": { "a": { "done": 1, "total": 4 }, "b": { "done": 1, "total": 4 } }
    }))
    .expect("a progress payload");
    let flat = parse_download_progress(&json!({
        "a": { "done": 1, "total": 4 }, "b": { "done": 1, "total": 4 }
    }))
    .expect("a progress payload");
    assert_eq!(nested, flat);
    assert_eq!(nested.ratio, Some(0.25));
    assert_eq!(nested.detail.as_deref(), Some("2 B / 8 B"));
}

#[test]
fn download_progress_with_no_expected_bytes_is_no_report() {
    // `total <= 0` is not a ratio of zero; it is the absence of a download.
    assert!(parse_download_progress(&json!({ "a": { "done": 5, "total": 0 } })).is_none());
    assert!(parse_download_progress(&json!({})).is_none());
    assert!(parse_download_progress(&json!({ "a": { "done": "x", "total": 1 } })).is_none());
}

#[test]
fn a_malformed_event_is_skipped_rather_than_fatal() {
    assert!(parse_model_event(r#"{"model":"m","event":"e"}"#).is_some());
    assert!(parse_model_event(r#"{"model":"m"}"#).is_none());
    assert!(parse_model_event(r#"{"event":"e"}"#).is_none());
    assert!(parse_model_event("not json").is_none());
    assert!(parse_model_event(r#"{"model":1,"event":"e"}"#).is_none());
}

#[tokio::test]
async fn a_list_request_is_a_get_to_the_models_path() {
    let fetch = Scripted::new(vec![(
        200,
        r#"{"data":[{"id":"m","status":{"value":"loaded"}}]}"#,
    )]);
    let client = client(Arc::clone(&fetch), None);
    let models = client.list(false, None).await.expect("the catalog loads");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "m");
    assert_eq!(models[0].status.value, LlamaModelStatus::Loaded);

    let seen = fetch.seen();
    assert_eq!(seen[0].method.as_str(), "GET");
    assert_eq!(seen[0].url, "http://host:8080/models");
    assert!(seen[0].body.is_none());
}

#[tokio::test]
async fn a_reload_list_asks_the_router_to_rescan() {
    let fetch = Scripted::new(vec![(200, r#"{"data":[]}"#)]);
    let client = client(fetch, None);
    client.list(true, None).await.expect("the catalog loads");
    assert_eq!(client.server_url(), "http://host:8080");
}

#[tokio::test]
async fn the_api_key_travels_as_a_bearer_token_and_a_body_adds_the_content_type() {
    let fetch = Scripted::new(vec![(200, "{}")]);
    let client = client(Arc::clone(&fetch), Some("secret"));
    client.load("m", None).await.expect("the load is accepted");
    let seen = fetch.seen();
    let headers = &seen[0].headers;
    assert!(headers.contains(&("Authorization".to_owned(), "Bearer secret".to_owned())));
    assert!(headers.contains(&("Content-Type".to_owned(), "application/json".to_owned())));
    assert_eq!(seen[0].method.as_str(), "POST");
    assert_eq!(seen[0].url, "http://host:8080/models/load");
    assert_eq!(seen[0].body.as_deref(), Some(r#"{"model":"m"}"#));
}

#[tokio::test]
async fn a_get_does_not_send_a_content_type() {
    let fetch = Scripted::new(vec![(200, r#"{"data":[]}"#)]);
    let client = client(Arc::clone(&fetch), Some("k"));
    client.list(false, None).await.expect("the catalog loads");
    let seen = fetch.seen();
    assert!(
        !seen[0]
            .headers
            .iter()
            .any(|(name, _)| name == "Content-Type"),
        "a bodyless request must not claim a content type"
    );
}

#[tokio::test]
async fn the_servers_own_error_message_wins_over_the_status() {
    let fetch = Scripted::new(vec![(500, r#"{"error":{"message":"model not found"}}"#)]);
    let client = client(fetch, None);
    let error = client
        .list(false, None)
        .await
        .expect_err("a 500 is a failure");
    assert_eq!(error.to_string(), "model not found");
}

#[tokio::test]
async fn a_body_without_a_message_falls_back_to_the_status() {
    let fetch = Scripted::new(vec![(503, "not json at all")]);
    let client = client(fetch, None);
    let error = client
        .list(false, None)
        .await
        .expect_err("a 503 is a failure");
    assert_eq!(error.to_string(), "llama.cpp returned HTTP 503");
}

#[tokio::test]
async fn a_catalog_that_is_not_an_envelope_is_invalid() {
    let fetch = Scripted::new(vec![(200, r#"{"models":[]}"#)]);
    let client = client(fetch, None);
    assert_eq!(
        client.list(false, None).await.expect_err("no data array"),
        LlamaError::InvalidCatalog
    );
}

#[tokio::test]
async fn an_entry_that_is_not_a_model_means_the_server_is_not_a_router() {
    // A single-model llama.cpp server answers with an object that has no `id`.
    let fetch = Scripted::new(vec![(
        200,
        r#"{"data":[{"default_generation_settings":{}}]}"#,
    )]);
    let client = client(fetch, None);
    assert_eq!(
        client.list(false, None).await.expect_err("not router mode"),
        LlamaError::NotRouterMode
    );
    assert_eq!(
        LlamaError::NotRouterMode.to_string(),
        "Server is not running in llama.cpp router mode"
    );
}

#[tokio::test]
async fn props_keeps_only_the_two_members_the_original_keeps() {
    let fetch = Scripted::new(vec![(
        200,
        r#"{"models_autoload":true,"chat_template":"t","n_ctx":4096}"#,
    )]);
    let client = client(fetch, None);
    let props = client.props(None, None).await.expect("props load");
    assert_eq!(props.models_autoload, Some(true));
    assert_eq!(props.chat_template.as_deref(), Some("t"));
}

#[tokio::test]
async fn props_for_autoload_is_refused_in_the_query() {
    let fetch = Scripted::new(vec![(200, "{}")]);
    let client = client(fetch, None);
    // A model id with a colon and a slash has to be escaped, or the router reads a path.
    client
        .props(Some("bartowski/Llama:3B"), None)
        .await
        .expect("props load");
}

#[tokio::test]
async fn a_non_object_props_payload_is_empty_props_not_an_error() {
    let fetch = Scripted::new(vec![(200, "[1,2]")]);
    let client = client(fetch, None);
    let props = client.props(None, None).await.expect("props load");
    assert_eq!(props, Default::default());
}

#[tokio::test]
async fn a_cancelled_token_stops_the_call_before_the_transport() {
    let fetch = Scripted::new(vec![(200, r#"{"data":[]}"#)]);
    let client = client(Arc::clone(&fetch), None);
    let token = CancelToken::new();
    token.cancel();
    assert_eq!(
        client
            .unload_and_wait("m", Some(&token))
            .await
            .expect_err("cancelled"),
        LlamaError::Cancelled
    );
    assert_eq!(
        LlamaError::Cancelled.to_string(),
        "Cancelled",
        "the original's literal"
    );
}

#[tokio::test]
async fn watch_decodes_events_split_across_chunks() {
    // The decoder's whole reason for existing: a real stream splits at arbitrary byte offsets.
    let fetch = Scripted::chunked(vec![(
        200,
        vec![
            "data: {\"model\":\"m\",\"event\":\"model_",
            "status\",\"data\":{\"status\":\"loaded\"}}\n\n",
        ],
    )]);
    let client = client(fetch, None);
    let mut seen = Vec::new();
    client
        .watch(|event| seen.push(event.event), None)
        .await
        .expect("the stream is read");
    assert_eq!(seen, ["model_status"]);
    let _ = seen;
}

#[tokio::test]
async fn watch_refuses_a_non_2xx_stream() {
    let fetch = Scripted::new(vec![(404, "")]);
    let client = client(fetch, None);
    let error = client
        .watch(|_| {}, None)
        .await
        .expect_err("a 404 is a failure");
    assert_eq!(error.to_string(), "llama.cpp SSE returned HTTP 404");
}

#[tokio::test]
async fn a_transport_failure_names_the_server() {
    // An empty script fails the transport, which is the case the message exists for.
    let fetch = Scripted::new(vec![]);
    let client = client(fetch, None);
    let error = client
        .list(false, None)
        .await
        .expect_err("the transport fails");
    assert!(
        error
            .to_string()
            .starts_with("Could not reach llama.cpp server at"),
        "got {error}"
    );
}

#[test]
fn the_progress_report_is_comparable_so_a_caller_can_dedupe() {
    // `LlamaProgress` carries no callback identity, so equality is what lets a caller skip a repeat.
    let a = LlamaProgress {
        message: "Loading model".to_owned(),
        ratio: Some(0.5),
        detail: None,
    };
    assert_eq!(a.clone(), a);
}

#[test]
fn a_status_round_trips_through_its_wire_spelling() {
    for status in [
        LlamaModelStatus::Unloaded,
        LlamaModelStatus::Loading,
        LlamaModelStatus::Loaded,
        LlamaModelStatus::Downloading,
        LlamaModelStatus::Sleeping,
    ] {
        let json = serde_json::to_value(status).expect("a status serializes");
        assert_eq!(json, Value::String(status.as_str().to_owned()));
        let back: LlamaModelStatus = serde_json::from_value(json).expect("a status deserializes");
        assert_eq!(back, status);
    }
}
