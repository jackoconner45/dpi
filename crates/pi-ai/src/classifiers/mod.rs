// Global classification, dispatch by classifier api: the classifier half of `models.ts`.
//
// `Models.classify` resolves auth, composes the options and then calls the provider's `classify`
// member, which routes on `model.api`. The per-provider route already exists
// ([`crate::provider_registry::Provider`] holds a [`ClassifierImplementations`] map); this module is
// the route for a caller that holds a model rather than a provider - an extension's `models.classify`
// through `core/model-registry.ts`, or any facade over a runtime whose providers were composed
// without classifier maps.
//
// [`ClassifierImplementations`]: crate::provider_registry::ClassifierImplementations
//
// The registry is the image registry's shape (see [`api_registry`]): process-wide, keyed by api id,
// registration replaces, and every registration is wrapped with an api check. The original registers
// its built-ins as an import side effect; Rust has no module side effects, so
// [`register_built_in_classifier_api_providers`] runs on first use behind a `OnceLock`.
//
// A model whose api nothing serves reports `Provider <id> has no classifier implementation for
// "<api>"` as an error result, which is what the original's per-provider map reports for an api it
// does not implement - so a caller sees the one shape for a missing implementation either way.

/// The classifier-api registry: the api id to adapter map.
pub mod api_registry;
/// The built-in classifier-api registrations.
pub mod register_builtins;

use std::sync::OnceLock;

use pi_ai_core::{ClassifierContext, ClassifierModel, ClassifierResult, PiDecisionOptions};

pub use api_registry::{
    ClassifierApiProvider, classifier_api_provider_source, get_classifier_api_provider,
    mismatched_api_message, no_provider_message, register_classifier_api_provider,
    registered_classifier_apis,
};
pub use register_builtins::register_built_in_classifier_api_providers;

use crate::dispatch::classifier_error_result;

/// The registration the original performs when its built-ins module is imported.
fn register_builtins_once() {
    static BUILTINS: OnceLock<()> = OnceLock::new();
    BUILTINS.get_or_init(register_built_in_classifier_api_providers);
}

/// `createProvider`'s `classify`, for this package's adapters: the api map as a dispatch.
///
/// A [`crate::models_facade::ClassifyDispatch`] for a caller that has no provider with a classifier
/// map. The missing-implementation message is the provider map's own sentence, so a caller cannot
/// tell which route answered, which is the point: the original has only one.
pub struct RegistryClassifiers;

#[async_trait::async_trait]
impl crate::models_facade::ClassifyDispatch for RegistryClassifiers {
    async fn classify(
        &self,
        model: &ClassifierModel,
        context: &ClassifierContext,
        options: Option<PiDecisionOptions>,
    ) -> ClassifierResult {
        register_builtins_once();
        let Some(provider) = get_classifier_api_provider(&model.api) else {
            return classifier_error_result(
                model,
                &crate::provider_registry::no_classifier_implementation_message(
                    model.provider.as_str(),
                    model.api.as_str(),
                ),
                false,
            );
        };
        (provider.classify)(model, context, options).await
    }
}

/// `classify`: run the adapter registered for the model's api.
///
/// The one failure reported here is a model whose api nothing serves; every adapter reports its own
/// failures as an error result, because `Models.classify` never rejects.
pub async fn classify(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: Option<PiDecisionOptions>,
) -> ClassifierResult {
    register_builtins_once();
    let Some(provider) = get_classifier_api_provider(&model.api) else {
        return classifier_error_result(model, &no_provider_message(model.api.as_str()), false);
    };
    (provider.classify)(model, context, options).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models_facade::ClassifyDispatch;

    fn context() -> ClassifierContext {
        ClassifierContext {
            state: pi_ai_core::json::JsonObject::new(),
            images: None,
            questions: pi_ai_core::json::OrderedMap::new(),
            extra: pi_ai_core::Extra::new(),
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

    /// The built-in registration the original gets from its import statement.
    #[test]
    fn importing_the_module_registers_every_builtin_adapter() {
        register_builtins_once();
        let apis = registered_classifier_apis();
        for api in [
            "pi-decision",
            "typesafe-system-one",
            "openai-decisions",
            "llama-cpp-classify",
            "cloudflare-workers-ai-system-one",
        ] {
            assert!(
                apis.iter().any(|registered| registered.as_str() == api),
                "{api} is registered"
            );
        }
    }

    /// A model whose api nothing serves gets the provider map's sentence, as an error result.
    #[tokio::test]
    async fn an_api_nothing_serves_is_reported_as_an_error_result() {
        let result = classify(&model("custom-classifiers"), &context(), None).await;
        assert_eq!(
            result.error_message.as_deref(),
            Some("No API provider registered for api: custom-classifiers")
        );
        assert_eq!(result.stop_reason, pi_ai_core::ClassifierStopReason::Error);
    }

    /// The dispatch form is what the facade holds: the same lookup, one message deeper.
    #[tokio::test]
    async fn the_dispatch_form_reports_a_missing_implementation_by_provider() {
        let result = RegistryClassifiers
            .classify(
                &model("custom-classifiers"),
                &context(),
                None,
            )
            .await;
        assert_eq!(
            result.error_message.as_deref(),
            Some("Provider p has no classifier implementation for \"custom-classifiers\"")
        );
    }
}
