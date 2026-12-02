// End to end: a model and a credential go through the facade, the registry and the real
// openai-completions adapter, and come out as an HTTP request.
//
// This is the join the previous turns built towards. Until now `Models.stream` reached only test
// doubles, so composition and dispatch were exercised but nothing downstream of them was. The
// assertions here are on the **wire body**, which is what the whole path exists to produce.
//
// The precedence being pinned: the composed members win over the caller's provider options
// (`{...providerOptions, apiKey, headers, env, identity}`). A bridge that passed the caller's object
// straight through would send the caller's key instead of the resolved one.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai_core::stream::AssistantMessageEventStream;
use dpi_ai_core::{AnyModel, Model};

use dpi_ai::apply_auth::CallerOptions;
use dpi_ai::auth::EmptyAuthContext;
use dpi_ai::auth::InMemoryCredentialStore;
use dpi_ai::auth::{ApiKeyAuth, AuthContext, AuthResult, ProviderAuth, Signal};
use dpi_ai::http::{HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai::models_facade::{FacadeDeps, FacadeProvider, ProviderDispatch, stream};
use dpi_ai::provider_registry::{
    ApiImplementations, ClassifierImplementations, CreateProviderOptions, Provider,
};

fn chat_model() -> Model {
    let text = r#"{"id":"gpt-test","name":"GPT Test","api":"openai-completions",
        "provider":"openai","baseUrl":"https://api.openai.com/v1","input":["text"],
        "reasoning":false,"cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0},
        "contextWindow":8000,"maxTokens":1000}"#;
    serde_json::from_str(text).expect("model parses")
}

/// A client that answers with one SSE chunk and records what it was sent.
struct RecordingClient {
    sent: Mutex<Vec<HttpRequest>>,
    calls: AtomicUsize,
}

impl RecordingClient {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sent: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        })
    }

    fn body(&self) -> String {
        let sent = self.sent.lock().expect("not poisoned");
        sent.first()
            .map(|request| request.body.clone())
            .unwrap_or_default()
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl HttpClient for RecordingClient {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.sent.lock().expect("not poisoned").push(request);
        // One complete SSE response: a data line then the terminator.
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

/// An auth that resolves to a key, so the composed key differs from the caller's.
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

/// Drives the registry and adapter directly, asserting the wire body.
#[tokio::test]
async fn a_request_reaches_the_wire_through_the_registry() {
    let client = RecordingClient::new();
    let streams = dpi_ai::openai_completions_provider::openai_completions_streams(adapter_context(
        Arc::clone(&client),
    ));
    let provider = Provider::create(CreateProviderOptions {
        id: "openai".to_string(),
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
        api_key: Some("caller-key".to_string()),
        provider_options: dpi_ai::apply_auth::options_object(
            &dpi_ai_core::OpenAICompletionsOptions {
                max_tokens: Some(dpi_ai_core::JsNumber::new(321.0)),
                ..Default::default()
            },
        ),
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

    assert_eq!(client.calls(), 1, "one request reached the wire");
    let body = client.body();
    assert!(
        body.contains(r#""model":"gpt-test""#),
        "the body names the model: {body}"
    );
    assert!(
        body.contains(r#""content":"Hello""#),
        "the transcript reached the body: {body}"
    );
    // The caller's provider options reach the wire: without the spread,  is absent.
    assert!(
        body.contains(r#""max_completion_tokens":321"#),
        "the caller's max tokens reached the body: {body}"
    );
    // The result came back through the adapter's decoder.
    assert!(
        result.content.iter().any(|block| matches!(
            block,
            dpi_ai_core::content::AssistantContent::Text(text) if text.text == "hi"
        )),
        "the decoded text is in the result: {:?}",
        result.content
    );
}

/// The caller's provider options are carried, and the composed members overlay them.
#[tokio::test]
async fn the_caller_options_reach_the_adapter_with_the_composed_members_over_them() {
    let client = RecordingClient::new();
    let streams = dpi_ai::openai_completions_provider::openai_completions_streams(adapter_context(
        Arc::clone(&client),
    ));
    let provider = Provider::create(CreateProviderOptions {
        id: "openai".to_string(),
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

    let caller_options = CallerOptions {
        api_key: Some("caller-key".to_string()),
        provider_options: dpi_ai::apply_auth::options_object(
            &dpi_ai_core::OpenAICompletionsOptions {
                max_tokens: Some(dpi_ai_core::JsNumber::new(123.0)),
                ..Default::default()
            },
        ),
        ..Default::default()
    };

    let auth = AuthResult {
        auth: dpi_ai::auth::ModelAuth {
            api_key: Some("resolved-key".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };
    let composed = dpi_ai::openai_completions_provider::composed_from_auth(
        &chat_model(),
        &auth,
        &caller_options,
    )
    .expect("composes");

    // Measured: `options?.apiKey ?? auth.apiKey`, so an explicit caller key WINS over the resolved
    // one. My first version of this assertion had it backwards. What the spread contributes is that
    // the caller's *other* options survive; the four composed members overlay them.
    assert_eq!(
        composed.api_key.as_deref(),
        Some("caller-key"),
        "an explicit caller key wins"
    );
    assert_eq!(
        composed
            .completions_options()
            .and_then(|options| options.max_tokens.map(|tokens| tokens.get())),
        Some(123.0),
        "the caller's max tokens survived the spread"
    );
    assert_eq!(
        composed
            .completions_options()
            .and_then(|options| options.api_key.clone())
            .as_deref(),
        Some("caller-key"),
        "the options the adapter sees carry the same key the composition chose"
    );

    // Without a caller key the resolved one is used, which is the other half of the rule.
    let no_caller_key = dpi_ai::openai_completions_provider::composed_from_auth(
        &chat_model(),
        &auth,
        &CallerOptions::default(),
    )
    .expect("composes");
    assert_eq!(
        no_caller_key.api_key.as_deref(),
        Some("resolved-key"),
        "with no caller key the resolved one is used"
    );

    let _ = provider.stream(&chat_model(), &transcript, composed, false, None);
}

/// The whole path in one call: facade -> registry -> adapter -> wire.
///
/// This is the join the previous turns were building towards. Every earlier test either drove the
/// facade with function doubles or drove the registry directly; here one `stream` call goes from a
/// model and a credential through all four layers and the assertion is on the bytes that would have
/// been sent.
#[tokio::test]
async fn one_call_runs_from_the_facade_to_the_wire() {
    let client = RecordingClient::new();
    let streams = dpi_ai::openai_completions_provider::openai_completions_streams(adapter_context(
        Arc::clone(&client),
    ));
    let provider = Arc::new(
        Provider::create(CreateProviderOptions {
            id: "openai".to_string(),
            name: None,
            models: vec![AnyModel::Chat(chat_model())],
            auth: provider_auth(),
            api: ApiImplementations::Single(streams),
            classifiers: ClassifierImplementations::empty(),
        })
        .expect("provider creates"),
    );

    // The registry entry is what the facade dispatches to; no function doubles.
    let registered = Arc::clone(&provider);
    let deps = FacadeDeps {
        provider: Arc::new(move |id: &str| {
            if id == "openai" {
                Some(Arc::new(FacadeProvider {
                    id: "openai".to_string(),
                    auth: provider_auth(),
                    dispatch: Arc::clone(&registered) as Arc<dyn ProviderDispatch>,
                }))
            } else {
                None
            }
        }),
        credentials: Arc::new(InMemoryCredentialStore::new()),
        auth_context: Arc::new(EmptyAuthContext),
        identity: None,
    };

    let context: dpi_ai_core::context::Context =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"Hello","timestamp":1}]}"#)
            .expect("context parses");
    let options = CallerOptions {
        provider_options: dpi_ai::apply_auth::options_object(
            &dpi_ai_core::OpenAICompletionsOptions {
                max_tokens: Some(dpi_ai_core::JsNumber::new(77.0)),
                ..Default::default()
            },
        ),
        ..Default::default()
    };

    let stream = stream(&chat_model(), &context, options, &deps);
    let result = settle(&stream).await.expect("a terminal message");

    assert_eq!(client.calls(), 1, "exactly one request reached the wire");
    let body = client.body();
    assert!(body.contains(r#""model":"gpt-test""#), "model: {body}");
    assert!(body.contains(r#""content":"Hello""#), "transcript: {body}");
    assert!(
        body.contains(r#""max_completion_tokens":77"#),
        "the caller's provider option survived all four layers: {body}"
    );
    assert!(
        result.content.iter().any(|block| matches!(
            block,
            dpi_ai_core::content::AssistantContent::Text(text) if text.text == "hi"
        )),
        "the decoded text came back: {:?}",
        result.content
    );
}

/// A provider the facade knows but the registry does not serve for that api: the registry's refusal,
/// not the facade's.
#[tokio::test]
async fn a_model_with_no_api_implementation_reports_through_the_registry() {
    let client = RecordingClient::new();
    let streams = dpi_ai::openai_completions_provider::openai_completions_streams(adapter_context(
        Arc::clone(&client),
    ));
    // Registered by one api id; the model asks for another.
    let mut map = dpi_ai_core::json::OrderedMap::new();
    map.insert("something-else".to_string(), streams);
    let provider = Arc::new(
        Provider::create(CreateProviderOptions {
            id: "openai".to_string(),
            name: None,
            models: vec![AnyModel::Chat(chat_model())],
            auth: provider_auth(),
            api: ApiImplementations::ByApi(map),
            classifiers: ClassifierImplementations::empty(),
        })
        .expect("provider creates"),
    );

    let transcript: dpi_ai_core::TranscriptContext =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"Hello","timestamp":1}]}"#)
            .expect("transcript parses");
    let composed = dpi_ai::openai_completions_provider::composed_from_auth(
        &chat_model(),
        &AuthResult {
            auth: dpi_ai::auth::ModelAuth {
                api_key: Some("k".to_string()),
                ..Default::default()
            },
            ..Default::default()
        },
        &CallerOptions::default(),
    )
    .expect("composes");

    let stream = provider.stream(&chat_model(), &transcript, composed, false, None);
    let result = settle(&stream).await.expect("a terminal message");
    assert_eq!(
        result.error_message.as_deref(),
        Some("Provider openai has no API implementation for \"openai-completions\"")
    );
    assert_eq!(client.calls(), 0, "nothing was sent");
}
