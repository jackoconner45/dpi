// The classifier-api registry: the per-api map `Models.classify` dispatches through.
//
// The original keeps classifiers per provider (`classifiers: { "pi-decision": ... }`), keyed by
// classifier api id. A caller that holds no provider - an extension's `models.classify`, or a
// registry facade - still has a model, and the model names its api. This registry is that map for
// the package's own adapters: keyed by api id, in registration order, with the same two observable
// decisions the image registry makes:
//
//   1. **Registration replaces by api id.** A second adapter for the same api id wins, and the first
//      registration's position is kept (`Map.set` on an existing key).
//   2. **The registered member is wrapped with an api check.** Calling it with a model whose `api`
//      is something else answers `Mismatched api: <model.api> expected <api>` as an error result,
//      which catches a factory wiring the wrong implementation to a model.
//
// `sourceId` is kept with the entry, as the image registry keeps it: it names where a registration
// came from, is not part of any decision, and is readable rather than dropped.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use dpi_ai_core::json::OrderedMap;
use dpi_ai_core::{ClassifierApi, ClassifierContext, ClassifierModel, ClassifierResult};

use crate::dispatch::classifier_error_result;
use crate::provider_registry::ClassifyMember;

/// One classifier adapter, as the registry stores it.
///
/// The member is the same [`ClassifyMember`] a provider holds, so an adapter registers with the
/// `classify_member` its module already exposes and nothing is re-wrapped to a second shape.
#[derive(Clone)]
pub struct ClassifierApiProvider {
    /// The classifier api id models select it by.
    pub api: ClassifierApi,
    /// The adapter.
    pub classify: ClassifyMember,
}

impl std::fmt::Debug for ClassifierApiProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClassifierApiProvider")
            .field("api", &self.api)
            .finish_non_exhaustive()
    }
}

/// One registry entry: the wrapped adapter and the source that registered it.
#[derive(Clone)]
struct RegisteredClassifierApiProvider {
    provider: ClassifierApiProvider,
    source_id: Option<String>,
}

/// The message a model on the wrong api reports.
#[must_use]
pub fn mismatched_api_message(model_api: &str, expected: &str) -> String {
    format!("Mismatched api: {model_api} expected {expected}")
}

/// The message a model whose api nothing serves reports.
#[must_use]
pub fn no_provider_message(api: &str) -> String {
    format!("No API provider registered for api: {api}")
}

/// Wraps a registration with the api check the original performs around every one.
fn api_checked(api: &ClassifierApi, inner: ClassifyMember) -> ClassifyMember {
    let expected = api.clone();
    Arc::new(
        move |model: &ClassifierModel, context: &ClassifierContext, options| {
            if model.api != expected {
                let message = mismatched_api_message(model.api.as_str(), expected.as_str());
                let model = model.clone();
                return Box::pin(async move { classifier_error_result(&model, &message, false) })
                    as std::pin::Pin<
                        Box<dyn std::future::Future<Output = ClassifierResult> + Send>,
                    >;
            }
            inner(model, context, options)
        },
    )
}

/// The process-wide registry, in registration order.
fn registry() -> &'static Mutex<OrderedMap<RegisteredClassifierApiProvider>> {
    static REGISTRY: OnceLock<Mutex<OrderedMap<RegisteredClassifierApiProvider>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(OrderedMap::new()))
}

/// `registerClassifierApiProvider`: registers (or replaces) the adapter for its api id.
pub fn register_classifier_api_provider(
    api: ClassifierApi,
    classify: ClassifyMember,
    source_id: Option<&str>,
) {
    let provider = ClassifierApiProvider {
        api: api.clone(),
        classify: api_checked(&api, classify),
    };
    let mut entries = registry().lock().unwrap_or_else(PoisonError::into_inner);
    entries.insert(
        api.as_str(),
        RegisteredClassifierApiProvider {
            provider,
            source_id: source_id.map(str::to_string),
        },
    );
}

/// `getClassifierApiProvider`: the adapter registered for an api id, if any.
#[must_use]
pub fn get_classifier_api_provider(api: &ClassifierApi) -> Option<ClassifierApiProvider> {
    let entries = registry().lock().unwrap_or_else(PoisonError::into_inner);
    entries
        .get(api.as_str())
        .map(|entry| entry.provider.clone())
}

/// The source id a registration carried, for a caller that wants to tell registrations apart.
#[must_use]
pub fn classifier_api_provider_source(api: &ClassifierApi) -> Option<String> {
    let entries = registry().lock().unwrap_or_else(PoisonError::into_inner);
    entries
        .get(api.as_str())
        .and_then(|entry| entry.source_id.clone())
}

/// Every registered api id, in registration order.
#[must_use]
pub fn registered_classifier_apis() -> Vec<ClassifierApi> {
    let entries = registry().lock().unwrap_or_else(PoisonError::into_inner);
    entries.keys().map(ClassifierApi::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member() -> ClassifyMember {
        Arc::new(
            |model: &ClassifierModel, _context: &ClassifierContext, _options| {
                let model = model.clone();
                Box::pin(
                    async move { classifier_error_result(&model, "reached the adapter", false) },
                )
                    as std::pin::Pin<Box<dyn std::future::Future<Output = ClassifierResult> + Send>>
            },
        )
    }

    fn context() -> ClassifierContext {
        ClassifierContext {
            state: dpi_ai_core::json::JsonObject::new(),
            images: None,
            questions: OrderedMap::new(),
            extra: dpi_ai_core::Extra::new(),
        }
    }

    fn model(api: &str) -> ClassifierModel {
        serde_json::from_str(&format!(
            r#"{{"type":"classifier","id":"m","name":"M","api":"{api}","provider":"p",
                "baseUrl":"https://example.test","input":["text"],
                "cost":{{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}},
                "contextWindow":8000}}"#
        ))
        .expect("model")
    }

    fn error_of(result: ClassifierResult) -> String {
        result.error_message.unwrap_or_default()
    }

    /// Its own api id: the registry is process-wide, so two tests sharing one id would replace each
    /// other's registration and make both order-dependent.
    #[tokio::test]
    async fn a_registered_provider_refuses_a_model_on_another_api() {
        register_classifier_api_provider(ClassifierApi::from("refusal-api"), member(), None);
        let provider =
            get_classifier_api_provider(&ClassifierApi::from("refusal-api")).expect("registered");
        let result = (provider.classify)(&model("other-api"), &context(), None).await;
        assert_eq!(
            error_of(result),
            "Mismatched api: other-api expected refusal-api"
        );
    }

    #[tokio::test]
    async fn a_matching_api_reaches_the_adapter() {
        register_classifier_api_provider(
            ClassifierApi::from("classifier-test-api"),
            member(),
            Some("suite"),
        );
        assert_eq!(
            classifier_api_provider_source(&ClassifierApi::from("classifier-test-api")).as_deref(),
            Some("suite")
        );
        let provider =
            get_classifier_api_provider(&ClassifierApi::from("classifier-test-api")).expect("reg");
        let result = (provider.classify)(&model("classifier-test-api"), &context(), None).await;
        assert!(result.answers.is_empty());
        assert_eq!(
            result.api,
            dpi_ai_core::ClassifierApi::from("classifier-test-api")
        );
        assert_eq!(error_of(result), "reached the adapter");
    }

    #[test]
    fn an_unregistered_api_has_no_provider() {
        assert!(get_classifier_api_provider(&ClassifierApi::from("nothing-registered")).is_none());
    }
}
