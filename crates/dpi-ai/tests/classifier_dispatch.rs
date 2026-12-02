// Classifier dispatch: the `classifiers` map on `Provider` and `Models.classify`.
//
// Measured from the real `createProvider` and `ModelsImpl.classify`:
//
//   * a provider with only classifiers creates fine (the "at least one of" rule counts them);
//   * a model whose classifier api has no implementation gets an error `ClassifierResult` with
//     `Provider <id> has no classifier implementation for "<api>"`;
//   * the facade reports a non-classifier model as `Model <p>/<m> is not a classifier model` before
//     any provider lookup, an unknown provider as `Unknown provider: <id>`, and a provider without
//     `classify` as `Provider <id> does not support classification`.

use std::sync::Arc;

use dpi_ai::apply_auth::CallerOptions;
use dpi_ai::auth::{EmptyAuthContext, InMemoryCredentialStore};
use dpi_ai::models_facade::{ClassifyDispatch, FacadeDeps, FacadeProvider, classify};
use dpi_ai::provider_registry::{
    ApiImplementations, ClassifierImplementations, ClassifyMember, CreateProviderOptions, Provider,
    ProviderStreams,
};
use dpi_ai_core::json::OrderedMap;
use dpi_ai_core::{
    AnyModel, ClassifierContext, ClassifierModel, ClassifierResult, ClassifierStopReason,
    DpiDecisionOptions, JsNumber, Model,
};

const MODEL: &str = r#"{"type":"classifier","id":"cls-1","name":"C","api":"pi-decision",
    "provider":"dpi","baseUrl":"https://gw.example/v1/","input":["text"],
    "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0.2},
    "contextWindow":8000}"#;

const CONTEXT: &str = r#"{"state":{},"questions":{"s":{"type":"bool",
    "instructions":"i","criteria":{"true":"t","false":"f"}}}}"#;

fn classifier_model() -> ClassifierModel {
    serde_json::from_str(MODEL).expect("model parses")
}

fn context() -> ClassifierContext {
    serde_json::from_str(CONTEXT).expect("context parses")
}

fn chat_model() -> Model {
    let text = r#"{"id":"m","name":"m","api":"openai-completions","provider":"dpi",
        "baseUrl":"https://x/v1","input":["text"],"reasoning":false,
        "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0},
        "contextWindow":8000,"maxTokens":1000}"#;
    serde_json::from_str(text).expect("model parses")
}

fn empty_streams() -> Arc<ProviderStreams> {
    let member: dpi_ai::provider_registry::StreamMember = Arc::new(|_, _, _| {
        let (sender, stream) = dpi_ai_core::stream::AssistantMessageEventStream::new(
            dpi_ai_core::stream::StreamTiming::frozen(),
        );
        sender.end(None);
        stream
    });
    Arc::new(ProviderStreams {
        stream: Arc::clone(&member),
        stream_simple: member,
    })
}

fn ok_result(model: &ClassifierModel) -> ClassifierResult {
    ClassifierResult {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        answers: OrderedMap::new(),
        usage: None,
        response_id: None,
        stop_reason: ClassifierStopReason::Stop,
        error_message: None,
        timestamp: JsNumber::new(1.0),
        extra: Default::default(),
    }
}

fn member(tag: &'static str) -> ClassifyMember {
    Arc::new(
        move |model: &ClassifierModel, _: &ClassifierContext, _: Option<DpiDecisionOptions>| {
            let mut result = ok_result(model);
            result.response_id = Some(tag.to_string());
            Box::pin(async move { result })
                as std::pin::Pin<Box<dyn std::future::Future<Output = ClassifierResult> + Send>>
        },
    )
}

fn classifiers(pairs: Vec<(&str, ClassifyMember)>) -> ClassifierImplementations {
    let mut map = OrderedMap::new();
    for (api, classify) in pairs {
        map.insert(api, classify);
    }
    ClassifierImplementations::by_api(map)
}

fn auth() -> dpi_ai::auth::ProviderAuth {
    dpi_ai::auth::ProviderAuth {
        api_key: None,
        oauth: None,
    }
}

/// A provider whose only implementation is a classifier map.
#[test]
fn a_classifiers_only_provider_creates() {
    let provider = Provider::create(CreateProviderOptions {
        id: "dpi".to_string(),
        name: None,
        models: vec![AnyModel::Classifier(classifier_model())],
        auth: auth(),
        api: ApiImplementations::ByApi(OrderedMap::new()),
        classifiers: classifiers(vec![("pi-decision", member("one"))]),
    })
    .expect("classifiers count as an implementation");
    assert_eq!(provider.all_models().len(), 1);
    assert!(provider.models().is_empty(), "no chat models");
}

/// A provider with nothing at all is still refused.
#[test]
fn an_empty_provider_is_still_refused() {
    let error = Provider::create(CreateProviderOptions {
        id: "p".to_string(),
        name: None,
        models: vec![],
        auth: auth(),
        api: ApiImplementations::ByApi(OrderedMap::new()),
        classifiers: ClassifierImplementations::empty(),
    })
    .expect_err("refused");
    assert_eq!(
        error,
        "Provider p: at least one of \"api\", \"images\", or \"classifiers\" is required."
    );
}

/// Dispatch routes by classifier api, and reports a missing one.
#[tokio::test]
async fn membership_dispatch_routes_and_reports() {
    let provider = Provider::create(CreateProviderOptions {
        id: "dpi".to_string(),
        name: None,
        models: vec![AnyModel::Classifier(classifier_model())],
        auth: auth(),
        api: ApiImplementations::Single(empty_streams()),
        classifiers: classifiers(vec![("pi-decision", member("one"))]),
    })
    .expect("creates");
    let hit = provider
        .classify(&classifier_model(), &context(), None)
        .await;
    assert_eq!(hit.stop_reason, ClassifierStopReason::Stop);
    assert_eq!(hit.response_id.as_deref(), Some("one"));

    let mut other = classifier_model();
    other.api = dpi_ai_core::ClassifierApi::from("openai-decisions");
    let miss = provider.classify(&other, &context(), None).await;
    assert_eq!(miss.stop_reason, ClassifierStopReason::Error);
    assert_eq!(
        miss.error_message.as_deref(),
        Some("Provider dpi has no classifier implementation for \"openai-decisions\"")
    );
}

struct NoClassify;

#[async_trait::async_trait]
impl ClassifyDispatch for NoClassify {
    async fn classify(
        &self,
        _model: &ClassifierModel,
        _context: &ClassifierContext,
        _options: Option<DpiDecisionOptions>,
    ) -> ClassifierResult {
        unreachable!()
    }
}

#[allow(dead_code)]
struct Passthrough {
    provider: Arc<Provider>,
}

#[async_trait::async_trait]
impl ClassifyDispatch for Passthrough {
    async fn classify(
        &self,
        model: &ClassifierModel,
        context: &ClassifierContext,
        options: Option<DpiDecisionOptions>,
    ) -> ClassifierResult {
        self.provider.classify(model, context, options).await
    }
}

fn deps(provider: FacadeProvider) -> FacadeDeps {
    let provider = Arc::new(provider);
    FacadeDeps {
        provider: Arc::new(move |id: &str| {
            if id == provider.id.as_str() {
                Some(Arc::clone(&provider))
            } else {
                None
            }
        }),
        credentials: Arc::new(InMemoryCredentialStore::new()),
        auth_context: Arc::new(EmptyAuthContext),
        identity: None,
    }
}

fn facade_provider(id: &str) -> FacadeProvider {
    FacadeProvider::from_functions(
        id,
        dpi_ai::auth::ProviderAuth {
            api_key: None,
            oauth: None,
        },
        dpi_ai::models_facade::FunctionDispatch {
            stream: None,
            stream_simple: None,
        },
    )
}

fn caller_options() -> CallerOptions {
    CallerOptions {
        api_key: None,
        env: None,
        headers: None,
        transform_headers: None,
        identity: None,
        session_id: None,
        provider_options: None,
        telemetry: None,
    }
}

/// A non-classifier model is refused by the guard, before any provider lookup.
///
/// `classify` takes a `&ClassifierModel`, so the type is checked at the boundary; this pins the
/// refusal message for the `AnyModel` path the facade asserts first.
#[test]
fn the_classifier_guard_reports_the_type() {
    let chat = AnyModel::Chat(chat_model());
    let refusal = dpi_ai::dispatch::require_classifier_model(&chat).expect_err("refuses");
    assert_eq!(refusal.message(), "Model dpi/m is not a classifier model");

    // Images need an image-accepting model.
    let mut text_only = classifier_model();
    let image_context: ClassifierContext =
        serde_json::from_str(r#"{"state":{},"questions":{"s":{"type":"bool","instructions":"i","criteria":{"true":"t","false":"f"}}},"images":[{"type":"image","data":"eA==","mimeType":"image/png"}]}"#)
            .expect("context parses");
    let refusal = dpi_ai::dispatch::require_classifier_input_supported(&text_only, &image_context)
        .expect_err("refuses");
    assert_eq!(
        refusal.message(),
        "Model dpi/cls-1 does not accept image input"
    );
    text_only.input.push(dpi_ai_core::ModelInputModality::Image);
    dpi_ai::dispatch::require_classifier_input_supported(&text_only, &image_context)
        .expect("image-accepting model passes");
}

/// An unknown provider is reported without dispatching.
#[tokio::test]
async fn an_unknown_provider_is_reported() {
    let no = NoClassify;
    // The fixture model names provider "dpi", which is registered; use a foreign one.
    let mut foreign = classifier_model();
    foreign.provider = dpi_ai_core::ProviderId::from("elsewhere");
    let result = classify(
        &foreign,
        &context(),
        &caller_options(),
        &deps(facade_provider("dpi")),
        Some(&no),
    )
    .await;
    assert_eq!(result.stop_reason, ClassifierStopReason::Error);
    assert_eq!(
        result.error_message.as_deref(),
        Some("Unknown provider: elsewhere")
    );
}

/// A provider without `classify` is reported.
#[tokio::test]
async fn a_provider_without_classify_is_reported() {
    let result = classify(
        &classifier_model(),
        &context(),
        &caller_options(),
        &deps(facade_provider("dpi")),
        None,
    )
    .await;
    assert_eq!(result.stop_reason, ClassifierStopReason::Error);
    assert_eq!(
        result.error_message.as_deref(),
        Some("Provider dpi does not support classification")
    );
}
