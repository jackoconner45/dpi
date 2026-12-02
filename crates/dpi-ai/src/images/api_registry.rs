// The image-API registry: `images-api-registry.ts`.
//
// `images.ts` dispatches on `model.api` through a module-level `Map`, so the registry is process-wide
// state in the original. It is process-wide here too - a `OnceLock` holding the same map, keyed by api
// id and kept in registration order - because the two decisions a caller can observe are the two the
// original makes:
//
//   1. **Registration replaces by api id.** A second provider for the same api id wins, and the first
//      registration's position is kept (`Map.set` on an existing key).
//   2. **The registered function is wrapped with an api check.** Calling it with a model whose `api`
//      is something else throws `Mismatched api: <model.api> expected <api>`, which is the check that
//      catches a provider factory wiring the wrong implementation to a model.
//
// The original's `sourceId` is kept with the entry: it names where a registration came from, so a
// caller can tell a builtin from its own. It is not part of any decision, and it is readable here
// rather than dropped.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use dpi_ai_core::json::OrderedMap;
use dpi_ai_core::{AssistantImages, ImageApi, ImageModel, ImagesContext, KnownImageApi};

use crate::images::options::ImagesOptions;
use crate::images::request::ImagesRequest;

/// A failure the dispatch itself reports, as a message.
///
/// The original throws from exactly two places - the registry's `api` mismatch and `images.ts`'s
/// missing provider - and every adapter catches its own failures into an `AssistantImages`. This type
/// is therefore always one of those two messages, and `Models.generateImages` turns it into the
/// error result the caller reads.
pub type ImagesError = String;

/// `ImagesApiFunction`: one image adapter, as the registry stores it.
///
/// Async and object-safe, so a registry entry can hold any adapter. The `request` argument is where
/// this crate puts the original's `fetch`, `signal` and clock; see [`ImagesRequest`].
#[async_trait::async_trait]
pub trait ImagesFunction: Send + Sync {
    /// Generates images for one prompt.
    async fn generate_images(
        &self,
        model: &ImageModel,
        context: &ImagesContext,
        options: Option<&ImagesOptions>,
        request: &ImagesRequest,
    ) -> Result<AssistantImages, ImagesError>;
}

/// `ImagesApiProvider`: an api id and the function that serves it.
#[derive(Clone)]
pub struct ImagesApiProvider {
    /// The api id models select it by.
    pub api: ImageApi,
    /// The adapter.
    pub generate_images: Arc<dyn ImagesFunction>,
}

impl std::fmt::Debug for ImagesApiProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ImagesApiProvider")
            .field("api", &self.api)
            .finish_non_exhaustive()
    }
}

/// One registry entry: the wrapped provider and the source that registered it.
#[derive(Clone)]
struct RegisteredImagesApiProvider {
    provider: ImagesApiProvider,
    source_id: Option<String>,
}

/// The api check the original's `wrapGenerateImages` performs around every registration.
struct ApiChecked {
    api: ImageApi,
    inner: Arc<dyn ImagesFunction>,
}

#[async_trait::async_trait]
impl ImagesFunction for ApiChecked {
    async fn generate_images(
        &self,
        model: &ImageModel,
        context: &ImagesContext,
        options: Option<&ImagesOptions>,
        request: &ImagesRequest,
    ) -> Result<AssistantImages, ImagesError> {
        if model.api != self.api {
            return Err(mismatched_api_message(
                model.api.as_str(),
                self.api.as_str(),
            ));
        }
        self.inner
            .generate_images(model, context, options, request)
            .await
    }
}

/// The message the original throws for a model on the wrong api.
#[must_use]
pub fn mismatched_api_message(model_api: &str, expected: &str) -> String {
    format!("Mismatched api: {model_api} expected {expected}")
}

/// The message `images.ts` throws when nothing serves the model's api.
#[must_use]
pub fn no_provider_message(api: &str) -> String {
    format!("No API provider registered for api: {api}")
}

/// The process-wide registry, in registration order.
fn registry() -> &'static Mutex<OrderedMap<RegisteredImagesApiProvider>> {
    static REGISTRY: OnceLock<Mutex<OrderedMap<RegisteredImagesApiProvider>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(OrderedMap::new()))
}

/// `registerImagesApiProvider`: registers (or replaces) the provider for its api id.
///
/// The registered function is wrapped with the api check, because the original wraps every
/// registration rather than trusting each adapter to check.
pub fn register_images_api_provider(
    api: ImageApi,
    generate_images: Arc<dyn ImagesFunction>,
    source_id: Option<&str>,
) {
    let provider = ImagesApiProvider {
        api: api.clone(),
        generate_images: Arc::new(ApiChecked {
            api: api.clone(),
            inner: generate_images,
        }),
    };
    let mut entries = registry().lock().unwrap_or_else(PoisonError::into_inner);
    entries.insert(
        api.as_str(),
        RegisteredImagesApiProvider {
            provider,
            source_id: source_id.map(str::to_string),
        },
    );
}

/// `getImagesApiProvider`: the provider registered for an api id, if any.
#[must_use]
pub fn get_images_api_provider(api: &ImageApi) -> Option<ImagesApiProvider> {
    let entries = registry().lock().unwrap_or_else(PoisonError::into_inner);
    entries
        .get(api.as_str())
        .map(|entry| entry.provider.clone())
}

/// The source id a registration carried, for a caller that wants to tell registrations apart.
#[must_use]
pub fn images_api_provider_source(api: &ImageApi) -> Option<String> {
    let entries = registry().lock().unwrap_or_else(PoisonError::into_inner);
    entries
        .get(api.as_str())
        .and_then(|entry| entry.source_id.clone())
}

/// Every registered api id, in registration order.
#[must_use]
pub fn registered_images_apis() -> Vec<ImageApi> {
    let entries = registry().lock().unwrap_or_else(PoisonError::into_inner);
    entries.keys().map(ImageApi::from).collect()
}

/// The one api id this package ships a first-party image adapter for.
#[must_use]
pub fn open_router_images_api() -> ImageApi {
    ImageApi::from(KnownImageApi::OpenRouterImages)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Stub;

    #[async_trait::async_trait]
    impl ImagesFunction for Stub {
        async fn generate_images(
            &self,
            model: &ImageModel,
            _context: &ImagesContext,
            _options: Option<&ImagesOptions>,
            request: &ImagesRequest,
        ) -> Result<AssistantImages, ImagesError> {
            Ok(AssistantImages {
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                output: Vec::new(),
                response_id: None,
                usage: None,
                stop_reason: dpi_ai_core::ImagesStopReason::Stop,
                error_message: None,
                timestamp: dpi_ai_core::JsNumber::new(request.timestamp),
                extra: dpi_ai_core::Extra::new(),
            })
        }
    }

    fn model(api: &str) -> ImageModel {
        serde_json::from_str(&format!(
            r#"{{"type":"image","id":"m","name":"M","api":"{api}","provider":"p",
                "baseUrl":"https://example.test","input":["text"],
                "cost":{{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}},"output":["image"]}}"#
        ))
        .expect("model")
    }

    fn request() -> ImagesRequest {
        ImagesRequest::new(Arc::new(crate::http::NoHttpClient), 1.0)
    }

    /// The wrapper is what reports a model on the wrong api, so the adapter is never entered.
    #[tokio::test]
    async fn a_registered_provider_refuses_a_model_on_another_api() {
        // Its own api id: the registry is process-wide, so two tests sharing one id would replace each
        // other's registration and make both order-dependent.
        register_images_api_provider(ImageApi::from("refusal-api"), Arc::new(Stub), None);
        let provider = get_images_api_provider(&ImageApi::from("refusal-api")).expect("registered");
        let error = provider
            .generate_images
            .generate_images(
                &model("other-api"),
                &ImagesContext::default(),
                None,
                &request(),
            )
            .await
            .expect_err("refuses");
        assert_eq!(error, "Mismatched api: other-api expected refusal-api");
    }

    #[tokio::test]
    async fn a_matching_api_reaches_the_adapter() {
        register_images_api_provider(ImageApi::from("test-api"), Arc::new(Stub), Some("suite"));
        assert_eq!(
            images_api_provider_source(&ImageApi::from("test-api")).as_deref(),
            Some("suite")
        );
        let provider = get_images_api_provider(&ImageApi::from("test-api")).expect("registered");
        let result = provider
            .generate_images
            .generate_images(
                &model("test-api"),
                &ImagesContext::default(),
                None,
                &request(),
            )
            .await
            .expect("answers");
        assert_eq!(result.stop_reason, dpi_ai_core::ImagesStopReason::Stop);
    }

    #[test]
    fn an_unregistered_api_has_no_provider() {
        assert!(get_images_api_provider(&ImageApi::from("nothing-registered-here")).is_none());
    }
}
