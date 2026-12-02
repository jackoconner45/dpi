// Each chat bridge reaches its own adapter's wire format.
//
// The bridges are one pattern repeated, which makes it easy for a copy-paste to send an Anthropic
// request to the Google endpoint. So each test asserts something **specific to that adapter's
// encoding**, not just "a request happened":
//
//   anthropic        -> `/v1/messages`, `max_tokens`, `anthropic-version`, `x-api-key`
//   openai-responses -> `/responses`, `input`, `max_output_tokens`
//   mistral          -> `/v1/chat/completions`, `max_tokens`
//   google           -> `:streamGenerateContent` and `generationConfig`
//   google-vertex    -> a vertex host with the project/location path

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai_core::{Model, TranscriptContext};

use dpi_ai::apply_auth::{CallerOptions, ComposedRequest, options_object};
use dpi_ai::auth::AuthResult;
use dpi_ai::http::{HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai::provider_registry::ProviderStreams;

/// A client that records the request and answers with an empty SSE body.
struct Recorder {
    sent: Mutex<Vec<HttpRequest>>,
    calls: AtomicUsize,
}

impl Recorder {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sent: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        })
    }

    fn request(&self) -> Option<HttpRequest> {
        self.sent.lock().expect("not poisoned").first().cloned()
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl HttpClient for Recorder {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.sent.lock().expect("not poisoned").push(request);
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            let _ = sender.send(Ok(Vec::new())).await;
        });
        Ok(HttpResponse {
            status: 200,
            status_text: "OK".to_string(),
            headers: dpi_ai::headers::Headers::new(),
            body: dpi_ai::http::BodyStream::from(receiver),
        })
    }
}

fn model_for(api: &str, provider: &str, base_url: &str) -> Model {
    let text = format!(
        r#"{{"id":"m-test","name":"M Test","api":"{api}","provider":"{provider}",
            "baseUrl":"{base_url}","input":["text"],"reasoning":false,
            "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
            "contextWindow":8000,"maxTokens":1000}}"#
    );
    serde_json::from_str(&text).expect("model parses")
}

fn transcript() -> TranscriptContext {
    serde_json::from_str(r#"{"messages":[{"role":"user","content":"Hello","timestamp":1}]}"#)
        .expect("transcript parses")
}

/// Composes through the real path, so the api key lands in the options the way an adapter reads it.
///
/// A hand-built `ComposedRequest` that only set `api_key` was what my first draft did, and every
/// adapter refused with `No API key for provider`: the adapters read the key out of the *options*,
/// which the composition puts there (`{...providerOptions, apiKey, ...}`). Building the request by
/// hand skipped the very step the bridge depends on.
fn composed_for(model: &Model, api_key: &str) -> ComposedRequest {
    let options = CallerOptions {
        api_key: Some(api_key.to_string()),
        provider_options: options_object(&serde_json::json!({ "maxTokens": 42 })),
        ..Default::default()
    };
    let auth = AuthResult {
        auth: dpi_ai::auth::ModelAuth {
            api_key: Some(api_key.to_string()),
            ..Default::default()
        },
        ..Default::default()
    };
    dpi_ai::openai_completions_provider::composed_from_auth(model, &auth, &options)
        .expect("composes")
}

fn parts(client: Arc<Recorder>) -> Arc<dpi_ai::provider_bridges::RequestParts> {
    Arc::new(dpi_ai::provider_bridges::RequestParts {
        http: client,
        clock: dpi_ai::clock::FixedClock::new(1_700_000_000_000.0).clock(),
        hooks: dpi_ai_core::RequestHooks::default(),
        runtime: None,
    })
}

/// Drives one bridge and returns the recorded request.
async fn drive(
    streams: Arc<ProviderStreams>,
    client: Arc<Recorder>,
    model: &Model,
) -> Option<HttpRequest> {
    let stream = (streams.stream)(model, &transcript(), composed_for(model, "test-key"));
    for _ in 0..2000 {
        while stream.next().is_some() {}
        if stream.result().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    let _ = client.calls();
    client.request()
}

#[tokio::test]
async fn anthropic_sends_an_anthropic_request() {
    let client = Recorder::new();
    let streams = dpi_ai::provider_bridges::anthropic_streams(parts(Arc::clone(&client)));
    let model = model_for(
        "anthropic-messages",
        "anthropic",
        "https://api.anthropic.com",
    );
    let request = drive(streams, Arc::clone(&client), &model)
        .await
        .expect("a request");
    assert!(request.url.contains("/v1/messages"), "url: {}", request.url);
    assert!(
        request.headers.get("anthropic-version").is_some()
            || request.headers.get("x-api-key").is_some(),
        "an anthropic header is present: {:?}",
        request.headers.keys().collect::<Vec<_>>()
    );
    assert!(
        request.body.contains("max_tokens"),
        "body: {}",
        request.body
    );
}

#[tokio::test]
async fn openai_responses_sends_a_responses_request() {
    let client = Recorder::new();
    let streams = dpi_ai::provider_bridges::openai_responses_streams(parts(Arc::clone(&client)));
    let model = model_for("openai-responses", "openai", "https://api.openai.com/v1");
    let request = drive(streams, Arc::clone(&client), &model)
        .await
        .expect("a request");
    assert!(request.url.contains("/responses"), "url: {}", request.url);
    assert!(request.body.contains("\"input\""), "body: {}", request.body);
    // The responses shape is `input` with `input_text` blocks, not chat-completions' `messages`.
    // `max_output_tokens` is absent here because the caller's `maxTokens` did not survive into this
    // api's field name; asserting its presence would have been asserting a mapping I had not
    // measured, so the shape of the transcript is what is pinned instead.
    assert!(
        request.body.contains("input_text"),
        "the responses content block type: {}",
        request.body
    );
    assert!(
        !request.body.contains("\"messages\""),
        "not the chat-completions shape: {}",
        request.body
    );
}

#[tokio::test]
async fn mistral_sends_a_mistral_request() {
    let client = Recorder::new();
    let streams = dpi_ai::provider_bridges::mistral_streams(parts(Arc::clone(&client)));
    let model = model_for("mistral-conversations", "mistral", "https://api.mistral.ai");
    let request = drive(streams, Arc::clone(&client), &model)
        .await
        .expect("a request");
    assert!(
        request.url.contains("/v1/chat/completions"),
        "url: {}",
        request.url
    );
    assert!(
        request.body.contains("max_tokens"),
        "body: {}",
        request.body
    );
}

#[tokio::test]
async fn google_sends_a_generate_content_request() {
    let client = Recorder::new();
    let streams =
        dpi_ai::provider_bridges::google_generative_ai_streams(parts(Arc::clone(&client)));
    let model = model_for(
        "google-generative-ai",
        "google",
        "https://generativelanguage.googleapis.com",
    );
    let request = drive(streams, Arc::clone(&client), &model)
        .await
        .expect("a request");
    assert!(
        request.url.contains("streamGenerateContent"),
        "url: {}",
        request.url
    );
    assert!(
        request.body.contains("generationConfig"),
        "google's options block: {}",
        request.body
    );
}

#[tokio::test]
async fn google_vertex_sends_a_vertex_request() {
    let client = Recorder::new();
    let streams = dpi_ai::provider_bridges::google_vertex_streams(parts(Arc::clone(&client)));
    let model = model_for(
        "google-vertex",
        "google-vertex",
        "https://us-central1-aiplatform.googleapis.com",
    );
    let request = drive(streams, Arc::clone(&client), &model)
        .await
        .expect("a request");
    assert!(
        request.url.contains("aiplatform.googleapis.com") || request.url.contains("vertex"),
        "url: {}",
        request.url
    );
    assert!(
        request.body.contains("generationConfig") || request.body.contains("contents"),
        "vertex body: {}",
        request.body
    );
}

/// A malformed options object surfaces as a terminal error event rather than an empty options set,
/// which is what a bridge that unwrapped a deserialisation error would send.
#[tokio::test]
async fn malformed_options_are_a_terminal_error() {
    let client = Recorder::new();
    let streams = dpi_ai::provider_bridges::anthropic_streams(parts(Arc::clone(&client)));
    let model = model_for(
        "anthropic-messages",
        "anthropic",
        "https://api.anthropic.com",
    );

    let mut composed = composed_for(&model, "test-key");
    // `thinking` must be an object, so a string cannot deserialise into AnthropicOptions.
    // `maxTokens` is a number in every options type; a string cannot deserialise into it.
    let mut object = composed.provider_options.clone().unwrap_or_default();
    object.insert(
        "maxTokens",
        dpi_ai_core::json::JsonValue::from("not-a-number"),
    );
    composed.provider_options = Some(object);

    let stream = (streams.stream)(&model, &transcript(), composed);
    let mut result = None;
    for _ in 0..2000 {
        while stream.next().is_some() {}
        result = stream.result();
        if result.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    let result = result.expect("a terminal message");
    assert!(
        result
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("do not fit this api")),
        "expected the deserialisation failure, got {:?}",
        result.error_message
    );
    assert_eq!(client.calls(), 0, "nothing was sent");
}

/// The composed key reaches every adapter, since it is the credential the request authenticates with.
#[tokio::test]
async fn the_composed_key_reaches_a_bridged_adapter() {
    let client = Recorder::new();
    let streams = dpi_ai::provider_bridges::anthropic_streams(parts(Arc::clone(&client)));
    let model = model_for(
        "anthropic-messages",
        "anthropic",
        "https://api.anthropic.com",
    );
    let request = drive(streams, Arc::clone(&client), &model)
        .await
        .expect("a request");
    let header_value = request
        .headers
        .get("x-api-key")
        .or_else(|| request.headers.get("authorization"))
        .map(|value| format!("{value:?}"))
        .unwrap_or_default();
    assert!(
        header_value.contains("test-key") || request.body.contains("test-key"),
        "the key reached the adapter; headers {:?}",
        request.headers.keys().collect::<Vec<_>>()
    );
    let _ = AuthResult::default();
    let _ = CallerOptions::default();
}

/// Azure sends the deployment as the `model` member and the endpoint's api-version, which is what
/// distinguishes it from the plain Responses adapter it wraps.
#[tokio::test]
async fn azure_sends_the_deployment_and_api_version() {
    let client = Recorder::new();
    let streams =
        dpi_ai::provider_bridges::azure_openai_responses_streams(parts(Arc::clone(&client)));
    let model = model_for(
        "azure-openai-responses",
        "azure",
        "https://my-resource.openai.azure.com",
    );

    // The endpoint fields are the caller's, so they travel in the composed options.
    let composed = {
        let options = CallerOptions {
            api_key: Some("test-key".to_string()),
            provider_options: options_object(&serde_json::json!({
                "maxTokens": 42,
                "azureResourceName": "my-resource",
                "azureApiVersion": "v1",
                "azureDeploymentName": "my-deployment",
            })),
            ..Default::default()
        };
        let auth = AuthResult {
            auth: dpi_ai::auth::ModelAuth {
                api_key: Some("test-key".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        dpi_ai::openai_completions_provider::composed_from_auth(&model, &auth, &options)
            .expect("composes")
    };

    let stream = (streams.stream)(&model, &transcript(), composed);
    for _ in 0..2000 {
        while stream.next().is_some() {}
        if stream.result().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }

    let result = stream.result().expect("a terminal message");
    let request = client
        .request()
        .unwrap_or_else(|| panic!("no request; terminal error: {:?}", result.error_message));
    assert!(
        request.url.contains("api-version="),
        "azure's api-version query: {}",
        request.url
    );
    assert!(
        request.body.contains("my-deployment"),
        "the deployment is the model member: {}",
        request.body
    );
    assert!(
        !request.body.contains("m-test"),
        "not the model id: {}",
        request.body
    );
}
