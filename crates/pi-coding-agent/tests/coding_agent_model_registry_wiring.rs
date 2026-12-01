// The model registry's request path and all-types availability, exercised against the real assembly.
//
// These are the gaps a Rust or JavaScript extension saw:
//
//   * `stream`/`streamSimple`/`complete` refused with "not ported" text even though `pi-ai`'s facade
//     is the assembly. A registry with no session transport now runs the facade itself, so the
//     refusal a bare registry gets is the facade's own answer for its input.
//   * `classify` and `generateImages` refused outright. Both now compose auth and dispatch through
//     `pi-ai`'s classifier and image registries.
//   * `getAvailableOfType` answered the chat list and nothing for image/classifier models. The
//     runtime now answers from every authenticated provider's whole catalog.
//
// Nothing here reaches the network: the unconfigured and local-address cases are the ones that prove
// the delegation, because each produces a message only the real assembly produces.

use std::sync::Arc;

use pi_ai::apply_auth::ComposedRequest;
use pi_ai::auth::{EnvApiKeyAuth, ProviderAuth};
use pi_ai::provider_registry::{
    ApiImplementations, ClassifierImplementations, CreateProviderOptions, Provider,
    ProviderStreams, StreamMember,
};
use pi_ai_core::stream::{AssistantMessageEventStream, StreamTiming};
use pi_ai_core::{
    AnyModel, ClassifierContext, ClassifierStopReason, Context, ImagesContext, Model, ModelType,
    TranscriptContext,
};

use pi_coding_agent::core::model_registry::ModelRegistry;
use pi_coding_agent::core::model_runtime::{ModelRuntime, ModelRuntimeOptions};

fn chat_model(provider: &str, id: &str) -> AnyModel {
    let text = format!(
        r#"{{"type":"chat","id":"{id}","name":"{id}","api":"dummy","provider":"{provider}",
            "baseUrl":"http://127.0.0.1:1/v1","input":["text"],"reasoning":false,
            "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
            "contextWindow":8000,"maxTokens":1000}}"#
    );
    AnyModel::Chat(serde_json::from_str(&text).expect("chat model parses"))
}

fn image_model(provider: &str, id: &str) -> AnyModel {
    let text = format!(
        r#"{{"type":"image","id":"{id}","name":"{id}","api":"openrouter-images",
            "provider":"{provider}","baseUrl":"http://127.0.0.1:1/v1","input":["text"],
            "cost":{{"input":1,"output":2,"cacheRead":0,"cacheWrite":0}},"output":["image"]}}"#
    );
    AnyModel::Image(serde_json::from_str(&text).expect("image model parses"))
}

fn classifier_model(provider: &str, id: &str) -> AnyModel {
    let text = format!(
        r#"{{"type":"classifier","id":"{id}","name":"{id}","api":"pi-decision",
            "provider":"{provider}","baseUrl":"http://127.0.0.1:1/v1","input":["text"],
            "cost":{{"input":1,"output":2,"cacheRead":0,"cacheWrite":0}},"contextWindow":8000}}"#
    );
    AnyModel::Classifier(serde_json::from_str(&text).expect("classifier model parses"))
}

fn classifier_context() -> ClassifierContext {
    ClassifierContext {
        state: pi_ai_core::json::JsonObject::new(),
        images: None,
        questions: pi_ai_core::json::OrderedMap::new(),
        extra: pi_ai_core::Extra::new(),
    }
}

fn empty_stream() -> AssistantMessageEventStream {
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
    sender.end(None);
    stream
}

fn stream_member() -> StreamMember {
    Arc::new(
        |_model: &Model, _context: &TranscriptContext, _options: ComposedRequest| empty_stream(),
    )
}

fn provider(id: &str, models: Vec<AnyModel>) -> Arc<Provider> {
    Arc::new(
        Provider::create(CreateProviderOptions {
            id: id.to_string(),
            name: None,
            models,
            auth: ProviderAuth {
                api_key: Some(Arc::new(EnvApiKeyAuth::new(
                    "Test provider",
                    Vec::<String>::new(),
                ))),
                oauth: None,
            },
            api: ApiImplementations::Single(Arc::new(ProviderStreams {
                stream: stream_member(),
                stream_simple: stream_member(),
            })),
            classifiers: ClassifierImplementations::empty(),
        })
        .expect("provider builds"),
    )
}

fn runtime(providers: Vec<Arc<Provider>>) -> Arc<ModelRuntime> {
    let runtime = Arc::new(ModelRuntime::build(
        ModelRuntimeOptions {
            models_path: None,
            ..Default::default()
        },
        "/tmp/model-registry-wiring-agent",
        providers,
        Arc::new(pi_coding_agent::core::provider_composer::ConfigComposer::new()),
    ));
    runtime.rebuild_providers();
    runtime
}

/// A registry with no session transport runs the facade itself: an unknown provider is the facade's
/// own terminal error event, not the old "needs the session transport" refusal.
#[tokio::test]
async fn a_stream_without_a_transport_answers_from_the_facade() {
    let registry = ModelRegistry::new(runtime(Vec::new()));
    let model = match chat_model("nowhere", "m") {
        AnyModel::Chat(model) => model,
        _ => unreachable!(),
    };
    let stream = registry
        .stream(&model, &Context::default(), None)
        .expect("the facade answers a stream");
    let mut stream = stream;
    while !stream.is_finished() {
        tokio::task::yield_now().await;
    }
    let message = stream.result().expect("a terminal message");
    assert_eq!(message.stop_reason, pi_ai_core::StopReason::Error);
    let text = message.error_message.clone().unwrap_or_default();
    assert!(
        text.contains("nowhere"),
        "the facade's unknown-provider answer, got {text:?}"
    );
    assert!(!text.contains("not ported"));
}

/// `classify` on a configured provider reaches the classifier adapter registered for the model's api
/// and reports its transport failure - the adapter's own sentence, not a missing-implementation gap.
#[tokio::test(flavor = "multi_thread")]
async fn classify_dispatches_through_the_classifier_registry() {
    let runtime = runtime(vec![provider("wire", vec![classifier_model("wire", "c")])]);
    runtime
        .set_runtime_api_key("wire", "test-key")
        .await
        .expect("key set");
    let handle = tokio::runtime::Handle::current();
    // The transport is the session's blocking handle for `classify`; the call itself goes through
    // the facade, so the transport is never asked for a stream.
    let transport = pi_agent::stream_fn(|_model, _context, _options| async { empty_stream() });
    let registry =
        Arc::new(ModelRegistry::new(Arc::clone(&runtime)).with_transport(transport, handle));
    let model = classifier_model("wire", "c");
    let result =
        tokio::task::spawn_blocking(move || registry.classify(&model, &classifier_context(), None))
            .await
            .expect("join")
            .expect("a classifier result");
    assert_eq!(result.stop_reason, ClassifierStopReason::Error);
    let text = result.error_message.clone().unwrap_or_default();
    // The adapter's own request path is what failed: `pi-decision` posts to `<base>/decision`.
    assert!(
        text.contains("/decision") || text.contains("Pi Decision"),
        "the pi-decision adapter answered, got {text:?}"
    );
    assert!(!text.contains("no classifier implementation"));
}

/// `generateImages` on a configured provider reaches the image adapter for the model's api.
#[tokio::test(flavor = "multi_thread")]
async fn generate_images_dispatches_through_the_image_registry() {
    let runtime = runtime(vec![provider("wire", vec![image_model("wire", "i")])]);
    runtime
        .set_runtime_api_key("wire", "test-key")
        .await
        .expect("key set");
    let handle = tokio::runtime::Handle::current();
    // The transport is the session's blocking handle for `classify`; the call itself goes through
    // the facade, so the transport is never asked for a stream.
    let transport = pi_agent::stream_fn(|_model, _context, _options| async { empty_stream() });
    let registry =
        Arc::new(ModelRegistry::new(Arc::clone(&runtime)).with_transport(transport, handle));
    let model = image_model("wire", "i");
    let result = tokio::task::spawn_blocking(move || {
        registry.generate_images(&model, &ImagesContext::default(), None)
    })
    .await
    .expect("join")
    .expect("an image result");
    assert_eq!(result.stop_reason, pi_ai_core::ImagesStopReason::Error);
    let text = result.error_message.clone().unwrap_or_default();
    assert!(
        !text.contains("no image generation implementation"),
        "the openrouter-images adapter answered, got {text:?}"
    );
}

/// `getAvailableOfType` answers image and classifier models, not just chat.
#[tokio::test]
async fn availability_answers_every_model_type() {
    let runtime = runtime(vec![provider(
        "wire",
        vec![
            chat_model("wire", "chat-1"),
            image_model("wire", "image-1"),
            classifier_model("wire", "classifier-1"),
        ],
    )]);
    runtime
        .set_runtime_api_key("wire", "test-key")
        .await
        .expect("key set");
    let registry = ModelRegistry::new(Arc::clone(&runtime));
    for (model_type, id) in [
        (ModelType::Chat, "chat-1"),
        (ModelType::Image, "image-1"),
        (ModelType::Classifier, "classifier-1"),
    ] {
        let available = registry.get_available_of_type(model_type, None).await;
        assert!(
            available.iter().any(|model| model.id() == id),
            "{model_type:?} availability answers {id}, got {:?}",
            available.iter().map(AnyModel::id).collect::<Vec<_>>()
        );
    }
    // The per-provider form checks that provider rather than the pass.
    let available = registry
        .get_available_of_type(ModelType::Image, Some("wire"))
        .await;
    assert_eq!(available.len(), 1);
    // An unconfigured provider answers nothing of any type.
    let unconfigured = registry
        .get_available_of_type(ModelType::Image, Some("absent"))
        .await;
    assert!(unconfigured.is_empty());
}

/// The model-type refusals that remain are about the argument, not a missing port.
#[test]
fn a_chat_model_is_refused_by_classify_and_generate_images() {
    let registry = ModelRegistry::new(runtime(Vec::new()));
    let model = chat_model("wire", "chat-1");
    let classify = registry
        .classify(&model, &classifier_context(), None)
        .expect_err("a chat model is not a classifier model");
    assert_eq!(classify, "Model wire/chat-1 is not a classifier model");
    let images = registry
        .generate_images(&model, &ImagesContext::default(), None)
        .expect_err("a chat model is not an image model");
    assert_eq!(images, "Model wire/chat-1 is not an image model");
}
