// The facade's stream assembly, over the measured rules in `models_facade.rs`.
//
// Each test pins one thing the original's `ModelsImpl.stream` does, measured against the real
// `createModels`:
//
//   * the provider is not called until the returned stream is drained;
//   * the provider receives a normalised transcript, not the caller's context;
//   * an unknown provider, a non-chat model and an unconfigured provider each end the stream with
//     one terminal error event carrying a specific message;
//   * a resolution failure keeps the provider from ever being called;
//   * `streamSimple` uses the simple member.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai_core::context::Context;
use dpi_ai_core::stream::AssistantMessageEventStream;
use dpi_ai_core::stream::StreamTiming;
use dpi_ai_core::{AnyModel, Model};

use dpi_ai::apply_auth::{CallerOptions, ComposedRequest};
use dpi_ai::auth::{ApiKeyAuth, AuthContext, AuthResult, EmptyAuthContext, ProviderAuth, Signal};
use dpi_ai::auth::{CredentialStore, InMemoryCredentialStore};
use dpi_ai::models_facade::{
    FacadeDeps, FacadeProvider, FunctionDispatch, StreamFn, stream, stream_simple,
};

fn chat_model(provider: &str) -> Model {
    let text = format!(
        r#"{{"id":"m","name":"m","api":"openai-completions","provider":"{provider}",
            "baseUrl":"https://model-base/v1","input":["text"],"reasoning":false,
            "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
            "contextWindow":8000,"maxTokens":1000}}"#
    );
    serde_json::from_str(&text).expect("model parses")
}

/// An auth that resolves to a key, or reports unconfigured, or fails.
enum FakeAuth {
    Configured,
    Unconfigured,
    Failing(String),
}

#[async_trait]
impl ApiKeyAuth for FakeAuth {
    fn name(&self) -> &str {
        "fake"
    }

    async fn resolve(
        &self,
        _ctx: &dyn AuthContext,
        _credential: Option<&dpi_ai::auth::ApiKeyCredential>,
        _signal: &Signal,
    ) -> Result<Option<AuthResult>, dpi_ai::auth::ModelsError> {
        match self {
            Self::Configured => Ok(Some(AuthResult {
                auth: dpi_ai::auth::ModelAuth {
                    api_key: Some("resolved".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })),
            Self::Unconfigured => Ok(None),
            Self::Failing(message) => Err(dpi_ai::auth::ModelsError::new(
                dpi_ai::auth::ModelsErrorCode::Auth,
                message.clone(),
            )),
        }
    }
}

fn provider_auth(auth: FakeAuth) -> ProviderAuth {
    ProviderAuth {
        api_key: Some(Arc::new(auth)),
        oauth: None,
    }
}

/// The composed key and base URL, as seen by a provider's stream function.
type ComposedSighting = Arc<Mutex<Option<(Option<String>, String)>>>;

/// A provider whose stream functions record that they ran, and hand back an empty stream.
struct Recorder {
    calls: Arc<AtomicUsize>,
    saw_transcript: Arc<Mutex<Option<Vec<String>>>>,
    saw_composed: ComposedSighting,
}

impl Recorder {
    fn new() -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            saw_transcript: Arc::new(Mutex::new(None)),
            saw_composed: Arc::new(Mutex::new(None)),
        }
    }

    fn stream_fn(&self) -> StreamFn {
        let calls = Arc::clone(&self.calls);
        let saw_transcript = Arc::clone(&self.saw_transcript);
        let saw_composed = Arc::clone(&self.saw_composed);
        Arc::new(
            move |_model: &Model,
                  context: &dpi_ai_core::TranscriptContext,
                  composed: &ComposedRequest| {
                calls.fetch_add(1, Ordering::SeqCst);
                *saw_transcript.lock().expect("not poisoned") = Some(
                    context
                        .messages
                        .iter()
                        .map(|message| message.role().to_string())
                        .collect(),
                );
                // Only the fields these tests assert, since `ComposedRequest` is not `Clone`
                // (it carries a boxed transform via the options, not the request).
                *saw_composed.lock().expect("not poisoned") = Some((
                    composed.api_key.clone(),
                    match &composed.model {
                        AnyModel::Chat(chat) => chat.base_url.clone(),
                        AnyModel::Image(image) => image.base_url.clone(),
                        AnyModel::Classifier(classifier) => classifier.base_url.clone(),
                    },
                ));
                finished_stream()
            },
        )
    }
}

/// A stream that is already finished, with no events: enough to prove the provider was reached.
fn finished_stream() -> AssistantMessageEventStream {
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
    sender.end(None);
    stream
}

fn deps(provider: FacadeProvider, store: Arc<dyn CredentialStore>) -> FacadeDeps {
    let provider = Arc::new(provider);
    FacadeDeps {
        provider: Arc::new(move |id: &str| {
            if id == provider.id.as_str() {
                Some(Arc::clone(&provider))
            } else {
                None
            }
        }),
        credentials: store,
        auth_context: Arc::new(EmptyAuthContext),
        identity: None,
    }
}

fn user_message(text: &str) -> Context {
    // Built from JSON rather than field construction: the message shapes are nested unions and the
    // point of these tests is the facade's order, not hand-building a transcript.
    let json = format!(r#"{{"messages":[{{"role":"user","content":"{text}","timestamp":1}}]}}"#);
    serde_json::from_str(&json).expect("context parses")
}

/// Collects the stream's events and returns its terminal result.
async fn drain(
    stream: &AssistantMessageEventStream,
) -> Option<dpi_ai_core::message::AssistantMessage> {
    let mut result = None;
    for _ in 0..2000 {
        while stream.next().is_some() {}
        result = stream.result();
        if result.is_some() {
            return result;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    result
}

fn error_text(message: &dpi_ai_core::message::AssistantMessage) -> String {
    message.error_message.clone().unwrap_or_default()
}

/// Measured: the stream returns before the provider is called; draining it calls the provider once.
#[tokio::test]
async fn the_provider_is_not_called_until_the_stream_is_drained() {
    let recorder = Recorder::new();
    let store = Arc::new(InMemoryCredentialStore::new());
    let provider = FacadeProvider::from_functions(
        "p",
        provider_auth(FakeAuth::Configured),
        FunctionDispatch {
            stream: Some(recorder.stream_fn()),
            stream_simple: Some(recorder.stream_fn()),
        },
    );
    let model = chat_model("p");
    let stream = stream(
        &model,
        &user_message("hi"),
        CallerOptions::default(),
        &deps(provider, store),
    );
    assert_eq!(recorder.calls.load(Ordering::SeqCst), 0, "not yet");

    let _ = drain(&stream).await;
    assert_eq!(recorder.calls.load(Ordering::SeqCst), 1, "called once");
}

/// Measured: the provider receives a normalised transcript and the composed options.
#[tokio::test]
async fn the_provider_receives_the_normalised_transcript_and_composed_options() {
    let recorder = Recorder::new();
    let store = Arc::new(InMemoryCredentialStore::new());
    let provider = FacadeProvider::from_functions(
        "p",
        provider_auth(FakeAuth::Configured),
        FunctionDispatch {
            stream: Some(recorder.stream_fn()),
            stream_simple: Some(recorder.stream_fn()),
        },
    );
    let model = chat_model("p");
    let stream = stream(
        &model,
        &user_message("hi"),
        CallerOptions::default(),
        &deps(provider, store),
    );
    let _ = drain(&stream).await;

    let roles = recorder
        .saw_transcript
        .lock()
        .expect("not poisoned")
        .clone()
        .expect("the provider saw a transcript");
    assert_eq!(roles, vec!["user"], "the caller's message reached it");
    let (api_key, base_url) = recorder
        .saw_composed
        .lock()
        .expect("not poisoned")
        .clone()
        .expect("composed");
    assert_eq!(
        api_key.as_deref(),
        Some("resolved"),
        "the resolved key is handed on"
    );
    assert_eq!(
        base_url, "https://model-base/v1",
        "the model reaches the provider"
    );
}

/// Measured: `Unknown provider: nope` as a terminal error event.
#[tokio::test]
async fn an_unknown_provider_ends_the_stream_with_its_message() {
    let store = Arc::new(InMemoryCredentialStore::new());
    let provider = FacadeProvider::from_functions(
        "p",
        provider_auth(FakeAuth::Configured),
        FunctionDispatch {
            stream: None,
            stream_simple: None,
        },
    );
    let model = chat_model("nope");
    let _ = provider;
    let deps = FacadeDeps {
        provider: Arc::new(|_: &str| None),
        credentials: store,
        auth_context: Arc::new(EmptyAuthContext),
        identity: None,
    };
    let stream = stream(&model, &user_message("hi"), CallerOptions::default(), &deps);
    let result = drain(&stream).await.expect("a result");
    assert_eq!(error_text(&result), "Unknown provider: nope");
}

/// Measured: `Provider is not configured: p`, and the provider is never called.
#[tokio::test]
async fn an_unconfigured_provider_refuses_and_is_never_called() {
    let recorder = Recorder::new();
    let store = Arc::new(InMemoryCredentialStore::new());
    let provider = FacadeProvider::from_functions(
        "p",
        provider_auth(FakeAuth::Unconfigured),
        FunctionDispatch {
            stream: Some(recorder.stream_fn()),
            stream_simple: Some(recorder.stream_fn()),
        },
    );
    let model = chat_model("p");
    let stream = stream(
        &model,
        &user_message("hi"),
        CallerOptions::default(),
        &deps(provider, store),
    );
    let result = drain(&stream).await.expect("a result");
    assert_eq!(error_text(&result), "Provider is not configured: p");
    assert_eq!(
        recorder.calls.load(Ordering::SeqCst),
        0,
        "resolution failed before dispatch"
    );
}

/// Measured: a resolution failure is wrapped with the provider, and the provider is never called.
#[tokio::test]
async fn a_resolution_failure_keeps_the_provider_from_being_called() {
    let recorder = Recorder::new();
    let store = Arc::new(InMemoryCredentialStore::new());
    let provider = FacadeProvider::from_functions(
        "p",
        provider_auth(FakeAuth::Failing("store exploded".to_string())),
        FunctionDispatch {
            stream: Some(recorder.stream_fn()),
            stream_simple: Some(recorder.stream_fn()),
        },
    );
    let model = chat_model("p");
    let stream = stream(
        &model,
        &user_message("hi"),
        CallerOptions::default(),
        &deps(provider, store),
    );
    let result = drain(&stream).await.expect("a result");
    assert_eq!(
        error_text(&result),
        "API key auth failed for provider p: store exploded",
        "measured, including the cause"
    );
    assert_eq!(recorder.calls.load(Ordering::SeqCst), 0);
}

/// A model whose type is not chat is refused before the provider lookup, so its message is the type.
#[tokio::test]
async fn a_non_chat_model_reports_its_type() {
    // The facade's entry takes a chat `Model`, so a non-chat model reaches it as an `AnyModel`
    // elsewhere; here the assert is exercised through the guard directly to pin the message.
    let image = AnyModel::Image(
        serde_json::from_str(
            r#"{"type":"image","id":"m","name":"m","api":"openai-images","provider":"p",
                "baseUrl":"https://x/v1","input":["text"],
                "cost":{"input":1,"output":2,"cacheRead":0,"cacheWrite":0},
                "output":["image"]}"#,
        )
        .expect("image model parses"),
    );
    assert_eq!(
        dpi_ai::dispatch::require_chat_model(&image)
            .expect_err("not a chat model")
            .message(),
        "Model p/m is not a chat model"
    );
}

/// `streamSimple` uses the provider's simple member, not the full one.
#[tokio::test]
async fn stream_simple_uses_the_simple_member() {
    let full_calls = Arc::new(AtomicUsize::new(0));
    let simple_calls = Arc::new(AtomicUsize::new(0));
    let full = Arc::clone(&full_calls);
    let simple = Arc::clone(&simple_calls);
    let full_fn: StreamFn = Arc::new(move |_, _, _| {
        full.fetch_add(1, Ordering::SeqCst);
        finished_stream()
    });
    let simple_fn: StreamFn = Arc::new(move |_, _, _| {
        simple.fetch_add(1, Ordering::SeqCst);
        finished_stream()
    });
    let store = Arc::new(InMemoryCredentialStore::new());
    let provider = FacadeProvider::from_functions(
        "p",
        provider_auth(FakeAuth::Configured),
        FunctionDispatch {
            stream: Some(full_fn),
            stream_simple: Some(simple_fn),
        },
    );
    let model = chat_model("p");
    let stream = stream_simple(
        &model,
        &user_message("hi"),
        CallerOptions::default(),
        &deps(provider, store),
    );
    let _ = drain(&stream).await;
    assert_eq!(
        full_calls.load(Ordering::SeqCst),
        0,
        "the full member is not used"
    );
    assert_eq!(simple_calls.load(Ordering::SeqCst), 1);
}

/// A provider that declares only `stream` refuses `streamSimple` by name rather than silently
/// dispatching the wrong member.
#[tokio::test]
async fn a_missing_simple_member_names_itself() {
    let recorder = Recorder::new();
    let store = Arc::new(InMemoryCredentialStore::new());
    let provider = FacadeProvider::from_functions(
        "p",
        provider_auth(FakeAuth::Configured),
        FunctionDispatch {
            stream: Some(recorder.stream_fn()),
            stream_simple: None,
        },
    );
    let model = chat_model("p");
    let stream = stream_simple(
        &model,
        &user_message("hi"),
        CallerOptions::default(),
        &deps(provider, store),
    );
    let result = drain(&stream).await.expect("a result");
    assert_eq!(
        error_text(&result),
        "Provider p does not implement streamSimple"
    );
    assert_eq!(recorder.calls.load(Ordering::SeqCst), 0);
}
