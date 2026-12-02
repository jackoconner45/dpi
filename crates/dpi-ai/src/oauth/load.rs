// The OAuth flow loaders: `packages/ai/src/auth/oauth/load.ts`.
//
// The original loads each flow through a *variable* specifier so a bundler cannot follow the import
// into Node-only code (`node:http` callback servers, `node:crypto`); a host that bundles dpi into one
// binary registers the flows up front with `registerBundledOAuthFlowLoaders`.
//
// Rust links every module in, so there is nothing to defer and nothing that can fail: each loader
// constructs the flow over the caller's [`OAuthContext`]. `registerBundledOAuthFlowLoaders` has no
// counterpart for the same reason - the registration it performs is the linking.
//
// The Radius flow is parameterized, which is why it is a constructor rather than a constant: a
// provider entry names the gateway and the label.

use std::sync::Arc;

use crate::auth::OAuthAuth;
use crate::oauth::anthropic::AnthropicOAuth;
use crate::oauth::github_copilot::GitHubCopilotOAuth;
use crate::oauth::kimi_coding::KimiCodingOAuth;
use crate::oauth::meta::MetaOAuth;
use crate::oauth::openai_chatgpt::OpenAIChatGPTOAuth;
use crate::oauth::openai_codex::OpenAICodexOAuth;
use crate::oauth::openrouter::OpenRouterOAuth;
use crate::oauth::radius::RadiusOAuth;
use crate::oauth::runtime::OAuthContext;
use crate::oauth::xai::XaiOAuth;

/// `loadAnthropicOAuth`.
#[must_use]
pub fn load_anthropic_oauth(context: &OAuthContext) -> Arc<dyn OAuthAuth> {
    Arc::new(AnthropicOAuth::new(context.clone()))
}

/// `loadOpenAICodexOAuth`.
#[must_use]
pub fn load_openai_codex_oauth(context: &OAuthContext) -> Arc<dyn OAuthAuth> {
    Arc::new(OpenAICodexOAuth::new(context.clone()))
}

/// `loadOpenAIChatGPTOAuth`.
#[must_use]
pub fn load_openai_chatgpt_oauth(context: &OAuthContext) -> Arc<dyn OAuthAuth> {
    Arc::new(OpenAIChatGPTOAuth::new(context.clone()))
}

/// `loadGitHubCopilotOAuth`, with the model ids dpi ships (see the module docs of
/// [`crate::oauth::github_copilot`]).
#[must_use]
pub fn load_github_copilot_oauth(
    context: &OAuthContext,
    known_model_ids: impl IntoIterator<Item = String>,
) -> Arc<dyn OAuthAuth> {
    Arc::new(GitHubCopilotOAuth::new(context.clone(), known_model_ids))
}

/// `loadOpenRouterOAuth`.
#[must_use]
pub fn load_openrouter_oauth(context: &OAuthContext) -> Arc<dyn OAuthAuth> {
    Arc::new(OpenRouterOAuth::new(context.clone()))
}

/// `loadKimiCodingOAuth`.
#[must_use]
pub fn load_kimi_coding_oauth(context: &OAuthContext) -> Arc<dyn OAuthAuth> {
    Arc::new(KimiCodingOAuth::new(context.clone()))
}

/// `loadMetaOAuth`.
#[must_use]
pub fn load_meta_oauth(context: &OAuthContext) -> Arc<dyn OAuthAuth> {
    Arc::new(MetaOAuth::new(context.clone()))
}

/// `loadXaiOAuth`.
#[must_use]
pub fn load_xai_oauth(context: &OAuthContext) -> Arc<dyn OAuthAuth> {
    Arc::new(XaiOAuth::new(context.clone()))
}

/// `loadRadiusOAuth`: the gateway-backed flow, named for the provider it serves.
#[must_use]
pub fn load_radius_oauth(
    context: &OAuthContext,
    name: impl Into<String>,
    gateway: &str,
) -> Arc<dyn OAuthAuth> {
    Arc::new(RadiusOAuth::new(context.clone(), name, gateway))
}
