// The registry rules `createProvider` applies, each measured against the real function.
//
//   * A provider with no api/images/classifiers is refused with a specific message.
//   * `name` defaults to the id.
//   * A single api serves every model.api; a map is picked by model.api.
//   * A model whose api has no implementation produces a terminal error event, not a throw.
//   * `getModels()` is the chat catalog; `getAllModels()` is everything.

use std::sync::{Arc, Mutex};

use dpi_ai_core::stream::{AssistantMessageEventStream, StreamTiming};
use dpi_ai_core::{AnyModel, Model, TranscriptContext};

use dpi_ai::apply_auth::ComposedRequest;
use dpi_ai::auth::ProviderAuth;
use dpi_ai::provider_registry::{
    ApiImplementations, ClassifierImplementations, CreateProviderOptions, Provider,
    no_api_implementation_message, no_implementations_message,
};

fn chat_model(id: &str, api: &str) -> AnyModel {
    let text = format!(
        r#"{{"type":"chat","id":"{id}","name":"{id}","api":"{api}","provider":"p",
            "baseUrl":"https://x/v1","input":["text"],"reasoning":false,
            "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
            "contextWindow":8000,"maxTokens":1000}}"#
    );
    AnyModel::Chat(serde_json::from_str(&text).expect("chat model parses"))
}

fn image_model(id: &str) -> AnyModel {
    let text = format!(
        r#"{{"type":"image","id":"{id}","name":"{id}","api":"openai-images","provider":"p",
            "baseUrl":"https://x/v1","input":["text"],
            "cost":{{"input":1,"output":2,"cacheRead":0,"cacheWrite":0}},"output":["image"]}}"#
    );
    AnyModel::Image(serde_json::from_str(&text).expect("image model parses"))
}

fn chat_typed(model: &AnyModel) -> Model {
    match model {
        AnyModel::Chat(chat) => chat.clone(),
        _ => panic!("not a chat model"),
    }
}

fn finished() -> AssistantMessageEventStream {
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
    sender.end(None);
    stream
}

/// A stream member that records its api and returns an empty stream.
fn recording(
    calls: Arc<Mutex<Vec<String>>>,
    tag: &'static str,
) -> dpi_ai::provider_registry::StreamMember {
    Arc::new(
        move |model: &Model, _context: &TranscriptContext, _options: ComposedRequest| {
            calls
                .lock()
                .expect("not poisoned")
                .push(format!("{tag}:{}", model.api.as_str()));
            finished()
        },
    )
}

fn streams(
    calls: Arc<Mutex<Vec<String>>>,
    tag: &'static str,
) -> Arc<dpi_ai::provider_registry::ProviderStreams> {
    Arc::new(dpi_ai::provider_registry::ProviderStreams {
        stream: recording(Arc::clone(&calls), tag),
        stream_simple: recording(calls, tag),
    })
}

fn auth() -> ProviderAuth {
    ProviderAuth {
        api_key: None,
        oauth: None,
    }
}

fn empty_composed(model: &Model) -> ComposedRequest {
    ComposedRequest {
        model: AnyModel::Chat(model.clone()),
        api_key: None,
        headers: None,
        env: None,
        identity: None,
        provider_options: None,
    }
}

fn transcript() -> TranscriptContext {
    TranscriptContext::default()
}

/// Measured: `Provider p: at least one of "api", "images", or "classifiers" is required.`
#[test]
fn a_provider_with_nothing_to_serve_is_refused() {
    assert_eq!(
        no_implementations_message("p"),
        "Provider p: at least one of \"api\", \"images\", or \"classifiers\" is required."
    );
    // An empty ByApi counts as nothing.
    let refused = Provider::create(CreateProviderOptions {
        id: "p".to_string(),
        name: None,
        models: vec![chat_model("m", "openai-completions")],
        auth: auth(),
        api: ApiImplementations::ByApi(dpi_ai_core::json::OrderedMap::new()),
        classifiers: dpi_ai::provider_registry::ClassifierImplementations::empty(),
    })
    .expect_err("refused");
    assert_eq!(refused, no_implementations_message("p"));
}

/// Measured: `name` defaults to the id.
#[test]
fn the_name_defaults_to_the_id() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let provider = Provider::create(CreateProviderOptions {
        id: "p".to_string(),
        name: None,
        models: vec![chat_model("m", "openai-completions")],
        auth: auth(),
        api: ApiImplementations::Single(streams(calls, "single")),
        classifiers: ClassifierImplementations::empty(),
    })
    .expect("creates");
    assert_eq!(provider.name, "p");

    let named = Provider::create(CreateProviderOptions {
        id: "p".to_string(),
        name: Some("Pretty".to_string()),
        models: vec![],
        auth: auth(),
        api: ApiImplementations::Single(streams(Arc::new(Mutex::new(Vec::new())), "single")),
        classifiers: ClassifierImplementations::empty(),
    })
    .expect("creates");
    assert_eq!(named.name, "Pretty");
}

/// Measured: a single api serves a model whose declared api it is not keyed by.
#[test]
fn a_single_api_serves_every_model_api() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let provider = Provider::create(CreateProviderOptions {
        id: "p".to_string(),
        name: None,
        models: vec![chat_model("m", "anthropic")],
        auth: auth(),
        api: ApiImplementations::Single(streams(Arc::clone(&calls), "single")),
        classifiers: ClassifierImplementations::empty(),
    })
    .expect("creates");
    let model = chat_typed(&chat_model("m", "anthropic"));
    let _ = provider.stream(&model, &transcript(), empty_composed(&model), false, None);
    assert_eq!(
        calls.lock().expect("not poisoned").clone(),
        vec!["single:anthropic"],
        "the single api was used despite the mismatched api id"
    );
}

/// Measured: a map is picked by `model.api`.
#[test]
fn a_map_is_picked_by_the_model_api() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut map = dpi_ai_core::json::OrderedMap::new();
    map.insert(
        "anthropic".to_string(),
        streams(Arc::clone(&calls), "anthropic"),
    );
    map.insert(
        "openai-completions".to_string(),
        streams(Arc::clone(&calls), "openai"),
    );
    let provider = Provider::create(CreateProviderOptions {
        id: "p".to_string(),
        name: None,
        models: vec![
            chat_model("m", "anthropic"),
            chat_model("n", "openai-completions"),
        ],
        auth: auth(),
        api: ApiImplementations::ByApi(map),
        classifiers: dpi_ai::provider_registry::ClassifierImplementations::empty(),
    })
    .expect("creates");

    for (id, api) in [("m", "anthropic"), ("n", "openai-completions")] {
        let model = chat_typed(&chat_model(id, api));
        let _ = provider.stream(&model, &transcript(), empty_composed(&model), false, None);
    }
    assert_eq!(
        calls.lock().expect("not poisoned").clone(),
        vec!["anthropic:anthropic", "openai:openai-completions"]
    );
}

/// Measured: a missing implementation is a terminal error event, not a thrown exception.
#[tokio::test]
async fn a_missing_implementation_is_a_terminal_error_event() {
    let mut map = dpi_ai_core::json::OrderedMap::new();
    map.insert(
        "anthropic".to_string(),
        streams(Arc::new(Mutex::new(Vec::new())), "anthropic"),
    );
    let provider = Provider::create(CreateProviderOptions {
        id: "p".to_string(),
        name: None,
        models: vec![chat_model("m", "unknown-api")],
        auth: auth(),
        api: ApiImplementations::ByApi(map),
        classifiers: dpi_ai::provider_registry::ClassifierImplementations::empty(),
    })
    .expect("creates");

    let model = chat_typed(&chat_model("m", "unknown-api"));
    // The call itself does not fail: it returns a stream.
    let stream = provider.stream(&model, &transcript(), empty_composed(&model), false, None);
    let result = wait_for_result(&stream).await.expect("a terminal message");
    assert_eq!(
        result.error_message.as_deref(),
        Some("Provider p has no API implementation for \"unknown-api\"")
    );
    assert_eq!(
        no_api_implementation_message("p", "unknown-api"),
        "Provider p has no API implementation for \"unknown-api\""
    );
}

/// Measured: `getModels()` is chat only; `getAllModels()` is every type.
#[test]
fn the_catalogs_split_by_type() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let provider = Provider::create(CreateProviderOptions {
        id: "p".to_string(),
        name: None,
        models: vec![chat_model("c", "openai-completions"), image_model("i")],
        auth: auth(),
        api: ApiImplementations::Single(streams(calls, "single")),
        classifiers: ClassifierImplementations::empty(),
    })
    .expect("creates");

    let chat = provider.models();
    let models: Vec<&str> = chat.iter().map(AnyModel::id).collect();
    assert_eq!(models, vec!["c"], "chat models only");
    let every = provider.all_models();
    let all: Vec<&str> = every.iter().map(AnyModel::id).collect();
    assert_eq!(all, vec!["c", "i"], "every type, in declaration order");
}

/// Polls a stream's result, since `result()` is synchronous here.
async fn wait_for_result(
    stream: &AssistantMessageEventStream,
) -> Option<dpi_ai_core::message::AssistantMessage> {
    for _ in 0..2000 {
        while stream.next().is_some() {}
        if let Some(result) = stream.result() {
            return Some(result);
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    stream.result()
}
