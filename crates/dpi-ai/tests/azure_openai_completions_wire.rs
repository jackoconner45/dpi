// Azure's `openai-completions` path: the endpoint resolves from the caller's Azure fields and
// the payload's `model` is the deployment name, the original's `azureStreams` wrapper.
//
// The model keeps its catalog id in the registry; only the wire request carries Azure coordinates:
// the URL comes from `azureBaseUrl` and `"model"` is the deployment name.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai_core::stream::AssistantMessageEventStream;
use dpi_ai_core::{AnyModel, Model};

use dpi_ai::apply_auth::CallerOptions;
use dpi_ai::auth::{ApiKeyAuth, AuthContext};
use dpi_ai::auth::{AuthResult, ProviderAuth, Signal};
use dpi_ai::http::{HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai::provider_registry::{
    ApiImplementations, ClassifierImplementations, CreateProviderOptions, Provider,
};

fn chat_model() -> Model {
    let text = r#"{"id":"gpt-5","name":"GPT-5","api":"openai-completions",
        "provider":"azure","baseUrl":"https://fallback.openai.azure.com/openai/v1","input":["text"],
        "reasoning":false,"cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0},
        "contextWindow":8000,"maxTokens":1000}"#;
    serde_json::from_str(text).expect("model parses")
}

/// A client that answers with one SSE chunk and records what it was sent.
struct RecordingClient {
    sent: Mutex<Vec<HttpRequest>>,
}

impl RecordingClient {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sent: Mutex::new(Vec::new()),
        })
    }

    fn request(&self) -> HttpRequest {
        self.sent
            .lock()
            .expect("not poisoned")
            .first()
            .cloned()
            .expect("one request")
    }
}

#[async_trait]
impl HttpClient for RecordingClient {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.sent.lock().expect("not poisoned").push(request);
        let chunk = br#"data: {"id":"c","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}

data"#
        .to_vec();
        let (sender, receiver) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            let _ = sender.send(Ok(chunk)).await;
        });
        Ok(HttpResponse {
            status: 200,
            status_text: "OK".to_string(),
            headers: dpi_ai::headers::Headers::new(),
            body: dpi_ai::http::BodyStream::from(receiver),
        })
    }
}

/// An auth that resolves to a key.
struct ResolvingKey;

#[async_trait]
impl ApiKeyAuth for ResolvingKey {
    fn name(&self) -> &str {
        "resolving"
    }

    async fn resolve(
        &self,
        _ctx: &dyn AuthContext,
        _credential: Option<&dpi_ai::auth::ApiKeyCredential>,
        _signal: &Signal,
    ) -> Result<Option<AuthResult>, dpi_ai::auth::ModelsError> {
        Ok(Some(AuthResult {
            auth: dpi_ai::auth::ModelAuth {
                api_key: Some("resolved-key".to_string()),
                ..Default::default()
            },
            ..Default::default()
        }))
    }
}

fn provider_auth() -> ProviderAuth {
    ProviderAuth {
        api_key: Some(Arc::new(ResolvingKey)),
        oauth: None,
    }
}

fn adapter_context(
    client: Arc<RecordingClient>,
) -> Arc<dpi_ai::openai_completions_provider::AdapterContext> {
    Arc::new(dpi_ai::openai_completions_provider::AdapterContext {
        http: client,
        clock: dpi_ai::clock::FixedClock::new(1_700_000_000_000.0).clock(),
        hooks: dpi_ai_core::RequestHooks::default(),
        runtime: None,
    })
}

async fn settle(
    stream: &AssistantMessageEventStream,
) -> Option<dpi_ai_core::message::AssistantMessage> {
    for _ in 0..3000 {
        while stream.next().is_some() {}
        if let Some(result) = stream.result() {
            return Some(result);
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    stream.result()
}

/// The Azure wrapper resolves the endpoint and sends the deployment name as the payload's model.
#[tokio::test]
async fn the_azure_wrapper_sends_the_deployment_name_to_the_resolved_endpoint() {
    let client = RecordingClient::new();
    let streams = dpi_ai::openai_completions_provider::azure_openai_completions_streams(
        adapter_context(Arc::clone(&client)),
    );
    let provider = Provider::create(CreateProviderOptions {
        id: "azure".to_string(),
        name: None,
        models: vec![AnyModel::Chat(chat_model())],
        auth: provider_auth(),
        api: ApiImplementations::Single(streams),
        classifiers: ClassifierImplementations::empty(),
    })
    .expect("provider creates");

    let transcript: dpi_ai_core::TranscriptContext =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"Hello","timestamp":1}]}"#)
            .expect("transcript parses");

    let options = CallerOptions {
        provider_options: dpi_ai::apply_auth::options_object(&serde_json::json!({
            "azureBaseUrl": "https://res.openai.azure.com/openai/v1",
            "azureDeploymentName": "dep-five",
        })),
        ..Default::default()
    };
    let auth = AuthResult {
        auth: dpi_ai::auth::ModelAuth {
            api_key: Some("resolved-key".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };
    let composed =
        dpi_ai::openai_completions_provider::composed_from_auth(&chat_model(), &auth, &options)
            .expect("composes");

    let stream = provider.stream(&chat_model(), &transcript, composed, false, None);
    let result = settle(&stream).await.expect("a terminal message");

    let request = client.request();
    assert!(
        request
            .url
            .starts_with("https://res.openai.azure.com/openai/v1/chat/completions"),
        "the endpoint resolves from the caller field, not the model's fallback: {}",
        request.url
    );
    assert!(
        request.body.contains(r#""model":"dep-five""#),
        "the payload names the deployment: {}",
        request.body
    );
    assert!(
        result.content.iter().any(|block| matches!(
            block,
            dpi_ai_core::content::AssistantContent::Text(text) if text.text == "hi"
        )),
        "the decoded text is in the result: {:?}",
        result.content
    );
}

/// Without caller fields the model's own base URL is the endpoint and its id is the model.
#[tokio::test]
async fn without_azure_fields_the_model_keeps_its_own_coordinates() {
    let client = RecordingClient::new();
    let streams = dpi_ai::openai_completions_provider::azure_openai_completions_streams(
        adapter_context(Arc::clone(&client)),
    );
    let provider = Provider::create(CreateProviderOptions {
        id: "azure".to_string(),
        name: None,
        models: vec![AnyModel::Chat(chat_model())],
        auth: provider_auth(),
        api: ApiImplementations::Single(streams),
        classifiers: ClassifierImplementations::empty(),
    })
    .expect("provider creates");

    let transcript: dpi_ai_core::TranscriptContext =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"Hello","timestamp":1}]}"#)
            .expect("transcript parses");

    let options = CallerOptions::default();
    let auth = AuthResult {
        auth: dpi_ai::auth::ModelAuth {
            api_key: Some("resolved-key".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };
    let composed =
        dpi_ai::openai_completions_provider::composed_from_auth(&chat_model(), &auth, &options)
            .expect("composes");

    let stream = provider.stream(&chat_model(), &transcript, composed, false, None);
    settle(&stream).await.expect("a terminal message");

    let request = client.request();
    assert!(
        request
            .url
            .starts_with("https://fallback.openai.azure.com/openai/v1/chat/completions"),
        "the model's base URL is the fallback endpoint: {}",
        request.url
    );
    assert!(
        request.body.contains(r#""model":"gpt-5""#),
        "no deployment configured, the catalog id stays: {}",
        request.body
    );
}
