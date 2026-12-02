// Global image generation: `images.ts`.
//
// `generateImages` dispatches on `model.api` through the image-API registry:
//
//     registered api    -> the adapter runs
//     no registered api -> `No API provider registered for api: <api>`
//
// The original also *registers* its built-ins as a side effect of importing this module
// (`import "./providers/images/register-builtins.ts"`). Rust has no module side effects, so the same
// registration happens on first use, behind a `OnceLock`: a caller that never generates an image never
// registers an adapter, and the first call sees exactly what the original's import would have left
// behind.
//
// Auth is not resolved here: the original's comment is explicit that `options.apiKey` must be passed in
// and that `Models.generateImages()` is the entry point that resolves provider auth. That facade
// method is [`crate::models_facade::generate_images`].

/// The image-API registry: `images-api-registry.ts`.
pub mod api_registry;
/// The static image-model catalog reads: `image-models.ts`.
pub mod image_models;
/// The OpenRouter image adapter: `api/openrouter-images.ts`.
pub mod openrouter_images;
/// `ImagesOptions` from `types.ts`, read only by the image adapters.
pub mod options;
/// The built-in registrations: `providers/images/register-builtins.ts`.
pub mod register_builtins;
/// What one image request needs beyond its options: transport, hooks, clock.
pub mod request;

use std::sync::OnceLock;

use dpi_ai_core::{AssistantImages, ImageModel, ImagesContext};

pub use api_registry::{
    ImagesApiProvider, ImagesError, ImagesFunction, get_images_api_provider,
    mismatched_api_message, no_provider_message, register_images_api_provider,
    registered_images_apis,
};
pub use image_models::ImageModels;
pub use openrouter_images::{
    OpenRouterImages, build_params as build_open_router_images_params,
    chat_completions_url as open_router_images_url,
    generate_images as generate_images_open_router_api, parse_data_url,
    parse_usage as parse_open_router_images_usage,
};
pub use options::ImagesOptions;
pub use register_builtins::{generate_images_open_router, register_built_in_images_api_providers};
pub use request::ImagesRequest;

/// The registration `images.ts` performs when it is imported.
fn register_builtins_once() {
    static BUILTINS: OnceLock<()> = OnceLock::new();
    BUILTINS.get_or_init(register_built_in_images_api_providers);
}

/// `createProvider`'s `generateImages`: the provider's images map, for this package's providers.
///
/// The original's provider holds its own map of api id to image implementation and reports a missing
/// one as `Provider <id> has no image generation implementation for "<api>"`. This package's providers
/// register into the global image registry, so that map *is* the registry and this is the member the
/// facade calls.
pub struct RegistryImages;

#[async_trait::async_trait]
impl crate::models_facade::ImagesDispatch for RegistryImages {
    async fn generate_images(
        &self,
        model: &ImageModel,
        context: &ImagesContext,
        options: ImagesOptions,
        request: &ImagesRequest,
    ) -> AssistantImages {
        register_builtins_once();
        let Some(provider) = get_images_api_provider(&model.api) else {
            return crate::models_facade::image_error_result(
                model,
                &format!(
                    "Provider {} has no image generation implementation for \"{}\"",
                    model.provider.as_str(),
                    model.api.as_str()
                ),
                false,
                request.timestamp,
            );
        };
        match provider
            .generate_images
            .generate_images(model, context, Some(&options), request)
            .await
        {
            Ok(result) => result,
            Err(message) => {
                crate::models_facade::image_error_result(model, &message, false, request.timestamp)
            }
        }
    }
}

/// `generateImages`: generate images with the adapter registered for the model's api.
///
/// The one failure reported here is a model whose api nothing serves, which the original throws; the
/// adapters catch their own.
pub async fn generate_images(
    model: &ImageModel,
    context: &ImagesContext,
    options: Option<&ImagesOptions>,
    request: &ImagesRequest,
) -> Result<AssistantImages, ImagesError> {
    register_builtins_once();
    let provider = get_images_api_provider(&model.api)
        .ok_or_else(|| no_provider_message(model.api.as_str()))?;
    provider
        .generate_images
        .generate_images(model, context, options, request)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::NoHttpClient;

    fn model(api: &str) -> ImageModel {
        serde_json::from_str(&format!(
            r#"{{"type":"image","id":"m","name":"M","api":"{api}","provider":"openrouter",
                "baseUrl":"https://example.test","input":["text"],
                "cost":{{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}},"output":["image"]}}"#
        ))
        .expect("model")
    }

    /// The built-in registration the original gets from its import statement.
    #[test]
    fn importing_the_module_registers_the_builtin_adapter() {
        register_builtins_once();
        assert_eq!(
            get_images_api_provider(&dpi_ai_core::ImageApi::from("openrouter-images"))
                .map(|provider| provider.api.as_str().to_string())
                .as_deref(),
            Some("openrouter-images")
        );
    }

    #[tokio::test]
    async fn an_api_nothing_serves_is_reported_by_name() {
        let request = ImagesRequest::new(std::sync::Arc::new(NoHttpClient), 1.0);
        let error = generate_images(
            &model("custom-images"),
            &ImagesContext::default(),
            None,
            &request,
        )
        .await
        .expect_err("refuses");
        assert_eq!(error, "No API provider registered for api: custom-images");
    }
}
