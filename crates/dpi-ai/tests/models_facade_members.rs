// The `Models` facade members beyond stream/streamSimple: `complete`, the availability reads,
// `withClientIdentity`, `hasApi` and the deferred trio's refusals.

use std::sync::Arc;

use async_trait::async_trait;

use dpi_ai::apply_auth::CallerOptions;
use dpi_ai::auth::{
    Credential, CredentialMutation, CredentialStore, EmptyAuthContext, EnvApiKeyAuth,
    InMemoryCredentialStore, ProviderAuth,
};
use dpi_ai::models_facade::{
    FacadeDeps, FacadeProvider, FunctionDispatch, StreamFn, cancel_deferred, complete,
    complete_simple, fetch_deferred, get_all_available, get_available, get_available_of_type,
    has_api, stream_deferred, with_client_identity,
};
use dpi_ai::provider_catalog::{Catalog, CatalogEntry, CatalogFilters};
use dpi_ai::provider_registry::{
    ApiImplementations, ClassifierImplementations, CreateProviderOptions, Provider, ProviderStreams,
};
use dpi_ai_core::context::Context;
use dpi_ai_core::stream::{AssistantMessageEventStream, StreamTiming};
use dpi_ai_core::{
    AnyModel, AssistantMessage, AssistantMessageEvent, DoneReason, JsNumber, Model, StopReason,
};

fn model(provider: &str, id: &str) -> Model {
    let text = format!(
        r#"{{"id":"{id}","name":"{id}","api":"openai-completions","provider":"{provider}",
            "baseUrl":"https://x/v1","input":["text"],"reasoning":false,
            "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
            "contextWindow":8000,"maxTokens":1000}}"#
    );
    serde_json::from_str(&text).expect("model parses")
}

fn context() -> Context {
    serde_json::from_str(r#"{"messages":[{"role":"user","content":"hi","timestamp":1}]}"#)
        .expect("context parses")
}

fn auth() -> ProviderAuth {
    ProviderAuth {
        api_key: Some(Arc::new(EnvApiKeyAuth::new(
            "Test key",
            vec!["TEST_API_KEY".to_string()],
        ))),
        oauth: None,
    }
}

struct StoreCredential(Credential);

#[async_trait]
impl CredentialMutation for StoreCredential {
    async fn apply(
        &self,
        _current: Option<Credential>,
    ) -> Result<Option<Credential>, dpi_ai::auth::ModelsError> {
        Ok(Some(self.0.clone()))
    }
}

struct SetUp {
    deps: FacadeDeps,
    store: Arc<InMemoryCredentialStore>,
}

async fn deps(provider: FacadeProvider) -> SetUp {
    let store = Arc::new(InMemoryCredentialStore::new());
    store
        .modify(
            provider.id.as_str(),
            &StoreCredential(Credential::ApiKey {
                key: Some("test-key".to_string()),
                env: None,
                extra: Default::default(),
            }),
        )
        .await
        .expect("stores");
    let provider = Arc::new(provider);
    let deps = FacadeDeps {
        provider: Arc::new(move |id: &str| {
            if id == provider.id.as_str() {
                Some(Arc::clone(&provider))
            } else {
                None
            }
        }),
        credentials: store.clone(),
        auth_context: Arc::new(EmptyAuthContext),
        identity: None,
    };
    SetUp { deps, store }
}

/// A dispatch whose stream immediately ends with one stop message.
fn stopping_dispatch(text: &str) -> FunctionDispatch {
    let text = text.to_string();
    let member: StreamFn = Arc::new(move |model, _, _| {
        let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        let mut message = AssistantMessage::pending(
            model.api.clone(),
            model.provider.clone(),
            model.id.clone(),
            JsNumber::new(1.0),
        );
        message.content = vec![dpi_ai_core::content::AssistantContent::Text(
            dpi_ai_core::content::TextContent {
                kind: dpi_ai_core::content::TextKind::Text,
                text: text.clone(),
                text_signature: None,
                extra: Default::default(),
            },
        )];
        message.stop_reason = StopReason::Stop;
        sender.push(AssistantMessageEvent::Done {
            reason: DoneReason::Stop,
            message: message.clone(),
            extra: Default::default(),
        });
        sender.end(Some(message));
        stream
    });
    FunctionDispatch {
        stream: Some(Arc::clone(&member)),
        stream_simple: Some(member),
    }
}

fn text_of(message: &AssistantMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|content| match content {
            dpi_ai_core::content::AssistantContent::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn complete_and_complete_simple_read_the_streams_result() {
    let provider = FacadeProvider::from_functions("p", auth(), stopping_dispatch("hello"));
    let setup = deps(provider).await;
    let message = complete(
        &model("p", "m"),
        &context(),
        CallerOptions::default(),
        &setup.deps,
    )
    .await;
    assert_eq!(text_of(&message), "hello");
    let message = complete_simple(
        &model("p", "m"),
        &context(),
        CallerOptions::default(),
        &setup.deps,
    )
    .await;
    assert_eq!(text_of(&message), "hello");
}

/// `hasApi` matches only chat models with exactly that api.
#[test]
fn has_api_narrows_chat_models() {
    let chat = AnyModel::Chat(model("p", "m"));
    assert!(has_api(&chat, "openai-completions"));
    assert!(!has_api(&chat, "openai-responses"));
    let image: AnyModel = serde_json::from_str(
        r#"{"type":"image","id":"i","name":"i","api":"openai-completions","provider":"p",
            "baseUrl":"https://x","input":["text"],"output":["image"],
            "cost":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0},"contextWindow":1}"#,
    )
    .expect("image model");
    assert!(
        !has_api(&image, "openai-completions"),
        "non-chat never matches"
    );
}

#[test]
fn with_client_identity_sets_the_default_identity() {
    let deps = FacadeDeps {
        provider: Arc::new(|_: &str| None),
        credentials: Arc::new(InMemoryCredentialStore::new()),
        auth_context: Arc::new(EmptyAuthContext),
        identity: None,
    };
    let identity = dpi_ai_core::ClientIdentity {
        version: Some("9.9.9".to_string()),
        ..Default::default()
    };
    let decorated = with_client_identity(&deps, identity.clone());
    assert_eq!(decorated.identity, Some(identity));
    assert!(deps.identity.is_none(), "the original deps are untouched");
}

fn empty_streams() -> Arc<ProviderStreams> {
    let member: dpi_ai::provider_registry::StreamMember = Arc::new(|_, _, _| {
        let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        sender.end(None);
        stream
    });
    Arc::new(ProviderStreams {
        stream: Arc::clone(&member),
        stream_simple: member,
    })
}

fn provider_with(models: Vec<AnyModel>) -> Arc<Provider> {
    Arc::new(
        Provider::create(CreateProviderOptions {
            id: "p".to_string(),
            name: None,
            models,
            auth: auth(),
            api: ApiImplementations::Single(empty_streams()),
            classifiers: ClassifierImplementations::empty(),
        })
        .expect("creates"),
    )
}

/// `getAvailable` still applies the per-provider filter, and the credential reaches it.
#[tokio::test]
async fn the_availability_reads_apply_the_provider_filter() {
    let provider = provider_with(vec![
        AnyModel::Chat(model("p", "a")),
        AnyModel::Chat(model("p", "b")),
    ]);
    let seen_credential = Arc::new(std::sync::Mutex::new(false));
    let recorder = Arc::clone(&seen_credential);
    let filter: dpi_ai::provider_catalog::CatalogFilter = Arc::new(move |models, _, credential| {
        *recorder.lock().expect("not poisoned") = credential.is_some();
        models
            .iter()
            .filter(|model| model.id() == "a")
            .cloned()
            .collect()
    });
    let mut catalog = Catalog::new();
    catalog.set_provider(CatalogEntry {
        provider,
        filters: CatalogFilters {
            filter: Some(filter),
            filter_all: None,
        },
    });
    let setup = deps(FacadeProvider::from_functions(
        "p",
        auth(),
        stopping_dispatch("x"),
    ))
    .await;
    let available = get_available(&catalog, &setup.deps, None).await;
    assert_eq!(available.len(), 1);
    assert_eq!(available[0].id, "a");
    assert!(
        *seen_credential.lock().expect("not poisoned"),
        "the filter saw the stored credential"
    );
    let all = get_all_available(&catalog, &setup.deps, None).await;
    assert_eq!(all.len(), 1, "the chat filter narrows the all-types list");
    let typed =
        get_available_of_type(dpi_ai_core::ModelType::Image, &catalog, &setup.deps, None).await;
    assert!(typed.is_empty());
}

#[tokio::test]
async fn logout_deletes_the_credential() {
    let setup = deps(FacadeProvider::from_functions(
        "p",
        auth(),
        stopping_dispatch("x"),
    ))
    .await;
    assert!(setup.store.read("p").await.expect("reads").is_some());
    dpi_ai::models_facade::logout("p", &setup.deps)
        .await
        .expect("logs out");
    assert!(setup.store.read("p").await.expect("reads").is_none());
}

/// The deferred trio is an explicit capability answer, not a silent absence.
#[tokio::test]
async fn the_deferred_members_refuse_by_name() {
    let provider = FacadeProvider::from_functions("p", auth(), stopping_dispatch("x"));
    let setup = deps(provider).await;
    let model = model("p", "m");
    let handle = dpi_ai_core::message::DeferredHandle {
        provider: "p".to_string(),
        model_id: "m".to_string(),
        api: "openai-completions".to_string(),
        id: "response_1".to_string(),
        expires_at: None,
        poll_after_ms: None,
        data: None,
        extra: Default::default(),
    };
    let message = fetch_deferred(&model, &handle, CallerOptions::default(), &setup.deps).await;
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        message.error_message.as_deref(),
        Some("Provider p does not support deferred responses")
    );
    let error = cancel_deferred(&model, &handle, CallerOptions::default(), &setup.deps)
        .await
        .expect_err("refuses");
    assert_eq!(
        error.message,
        "Provider p does not support deferred responses"
    );
    let stream = stream_deferred(&model, &handle, CallerOptions::default(), &setup.deps);
    let result = dpi_ai::stream::collect_events(&stream).await;
    assert!(matches!(
        result.last(),
        Some(AssistantMessageEvent::Error { .. })
    ));
}
