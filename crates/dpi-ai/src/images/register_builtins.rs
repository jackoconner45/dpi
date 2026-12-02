// The built-in image-api registrations: `providers/images/register-builtins.ts`.
//
// One registration today: `openrouter-images`. The original loads the adapter with a dynamic
// `import()` so the `openai` SDK is not pulled in unless an image is generated, and turns a failed load
// into an error result rather than a throw, so a caller that only imports the package pays nothing.
//
// Rust has no dynamic module load: the adapter is linked in, so there is nothing that can fail between
// the caller and the function. The load-error branch is therefore absent rather than emulated, and the
// registration names the same api id the original does.

use std::sync::Arc;

use dpi_ai_core::ImageApi;

use crate::images::api_registry::register_images_api_provider;
use crate::images::openrouter_images::{API, OpenRouterImages};

/// `generateImagesOpenRouter`: the registered `openrouter-images` function.
///
/// Returned as the adapter value rather than a wrapper: the wrapper existed to hold the resolved
/// module promise, which has no counterpart here.
#[must_use]
pub fn generate_images_open_router() -> Arc<OpenRouterImages> {
    Arc::new(OpenRouterImages)
}

/// `registerBuiltInImagesApiProviders`: registers every first-party image API.
pub fn register_built_in_images_api_providers() {
    register_images_api_provider(
        ImageApi::from(API),
        generate_images_open_router(),
        Some("builtin"),
    );
}
