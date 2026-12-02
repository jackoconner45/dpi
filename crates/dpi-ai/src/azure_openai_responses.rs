// The Azure OpenAI Responses adapter: `api/azure-openai-responses.ts`.
//
// Azure serves the same Responses wire as `openai-responses`, so this adapter is a wrapper, not a
// second implementation: it reuses the shared builder and stream and overrides exactly what Azure
// changes. Each override was measured from the original rather than inferred, and they are not all
// cosmetic.
//
//   1. **The URL.** `<base>/responses?api-version=<version>`, from
//      `azure_openai_config::resolve_azure_config`. The plain adapter appends `/responses` without a
//      query.
//   2. **The credential.** `api-key: <key>`, and *no* `authorization` header. Sending both, or a
//      bearer token alone, is the difference that makes an Azure request fail outright.
//   3. **The body.** Azure's `buildParams` sends `max_output_tokens` and `temperature` **ungated** -
//      the plain adapter only sends them when `compat.supportsMaxOutputTokens` and the caller is not
//      ChatGPT sign-in - and it has no `prompt_cache_retention` or `prompt_cache_options`. Its
//      `prompt_cache_key` depends on `promptCacheKeyMode` alone, where plain also suppresses it when
//      `cacheRetention` is `none`.
//   4. **The model member.** The deployment name, not the model id.
//
// Measured, for `model.baseUrl = "https://res.openai.azure.com/openai/v1"`, `sessionId = "s1"`, a
// reasoning model and a tool declared on a system message:
//
//     URL      https://res.openai.azure.com/openai/v1/responses?api-version=v1
//     headers  accept, api-key, content-type, user-agent, x-stainless-*
//     body     {"model":...,"input":[...],"stream":true,"prompt_cache_key":"s1","store":false,
//               "max_output_tokens":100,"temperature":0.5,"tools":[...],"tool_choice":"auto",
//               "reasoning":{...},"include":["reasoning.encrypted_content"]}
//
// That the sampling fields appear where the plain adapter omits them is the part I had wrong when I
// first wrote this file: I assumed Azure differed only in member order and wrote a reorder pass.
// Driving both adapters with the same options showed plain emits neither field, so the difference is
// behaviour, and it lives in `WireProfile` rather than in a reordering hack.

use crate::azure_openai_config::{
    AzureConfig, AzureEndpointOptions, resolve_azure_config, resolve_deployment_name,
};
use crate::openai_responses::{OpenAIResponsesRequest, WireProfile, build_request_with_wire};
use dpi_ai_core::Context;
use dpi_ai_core::Model;
use dpi_ai_core::OpenAIResponsesOptions;
use dpi_ai_core::stream::AssistantMessageEventStream;

/// `OPENAI_RESPONSES_MIN_OUTPUT_TOKENS`: Responses rejects `max_output_tokens` below 16.
pub const MIN_OUTPUT_TOKENS: f64 = 16.0;

/// The Azure-specific options: the shared Responses options plus the four endpoint fields.
pub struct AzureOpenAIResponsesOptions<'a> {
    /// The shared Responses options.
    pub responses: OpenAIResponsesOptions,
    /// The endpoint fields.
    pub endpoint: AzureEndpointOptions<'a>,
}

impl AzureOpenAIResponsesOptions<'_> {
    /// The options with no Azure-specific endpoint fields set.
    #[must_use]
    pub fn from_responses(responses: OpenAIResponsesOptions) -> Self {
        Self {
            responses,
            endpoint: AzureEndpointOptions::default(),
        }
    }
}

/// `resolveAzureConfig` for a model, which is where a request's endpoint comes from.
pub fn config_for(
    model: &Model,
    options: &AzureOpenAIResponsesOptions<'_>,
) -> Result<AzureConfig, String> {
    let base_url = if model.base_url.is_empty() {
        None
    } else {
        Some(model.base_url.as_str())
    };
    resolve_azure_config(base_url, &options.endpoint)
}

/// The deployment name the request body carries in place of the model id.
#[must_use]
pub fn deployment_for(model: &Model, options: &AzureOpenAIResponsesOptions<'_>) -> String {
    resolve_deployment_name(&model.id, &options.endpoint)
}

/// The request URL: the resolved base, `/responses`, and the api-version query.
///
/// The base has no trailing slash after `normalize_azure_base_url`, so one separator is appended
/// rather than the SDK's conditional one.
#[must_use]
pub fn request_url(config: &AzureConfig) -> String {
    format!(
        "{}/responses?api-version={}",
        config.base_url, config.api_version
    )
}

/// The credential header Azure expects, which replaces the plain adapter's bearer header.
#[must_use]
pub fn credential_header(api_key: &str) -> (&'static str, String) {
    ("api-key", api_key.to_string())
}

/// Whether a request carries a key at all, which the original checks before doing anything.
pub fn require_api_key<'a>(api_key: Option<&'a str>, provider: &str) -> Result<&'a str, String> {
    api_key.ok_or_else(|| format!("No API key for provider: {provider}"))
}

/// The `WireProfile` an Azure request uses: the deployment as the model member, Azure's parameter
/// rules, the api-version URL, and the `api-key` credential.
pub fn wire_profile(
    model: &Model,
    options: &AzureOpenAIResponsesOptions<'_>,
) -> Result<WireProfile, String> {
    let config = config_for(model, options)?;
    Ok(WireProfile {
        model_field: Some(deployment_for(model, options)),
        azure_params: true,
        url: Some(request_url(&config)),
        api_key_header: true,
        // Measured: Azure's `buildParams` reads `supportsStrictMode ?? true`, so a tool carries
        // `"strict":false` where the plain adapter would omit the member.
        strict_mode_default: Some(true),
        // Measured: Azure's client sends no `session-id`/`x-client-request-id`, even with a session.
        session_affinity_headers: false,
    })
}

/// `stream`: the shared Responses stream under Azure's wire profile.
///
/// The caller supplies the `OpenAIResponsesRequest` with `wire` set from `wire_profile`.
pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<&OpenAIResponsesOptions>,
    request: &OpenAIResponsesRequest,
) -> AssistantMessageEventStream {
    crate::openai_responses::stream(model, context, options, request)
}

/// The request Azure sends, for an oracle or a caller that preflights one.
pub fn build_request(
    model: &Model,
    context: &Context,
    options: Option<&OpenAIResponsesOptions>,
    azure: &AzureOpenAIResponsesOptions<'_>,
    request: &OpenAIResponsesRequest,
) -> Result<crate::http::HttpRequest, String> {
    let wire = wire_profile(model, azure)?;
    build_request_with_wire(
        model,
        context,
        options,
        request.clock.clone(),
        request.runtime.as_ref(),
        &request.hooks,
        &wire,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_url_appends_the_responses_path_and_api_version() {
        let config = AzureConfig {
            base_url: "https://res.openai.azure.com/openai/v1".to_string(),
            api_version: "v1".to_string(),
        };
        assert_eq!(
            request_url(&config),
            "https://res.openai.azure.com/openai/v1/responses?api-version=v1"
        );
    }

    #[test]
    fn the_credential_is_an_api_key_header_not_a_bearer_token() {
        assert_eq!(
            credential_header("secret"),
            ("api-key", "secret".to_string())
        );
    }

    #[test]
    fn a_missing_key_names_the_provider() {
        let error = require_api_key(None, "azure").expect_err("refuses");
        assert_eq!(error, "No API key for provider: azure");
        assert_eq!(require_api_key(Some("k"), "azure").expect("present"), "k");
    }

    /// The four differences, as measured: the deployment replaces the model id, the parameter rules
    /// are Azure's, `api-key` replaces the bearer header, and the URL carries the api-version.
    #[test]
    fn the_wire_profile_carries_every_difference() {
        let model = test_model();
        let endpoint = AzureEndpointOptions {
            azure_base_url: Some("https://res.openai.azure.com/openai/v1"),
            azure_deployment_name: Some("deployment"),
            ..AzureEndpointOptions::default()
        };
        let options = AzureOpenAIResponsesOptions {
            responses: OpenAIResponsesOptions::default(),
            endpoint,
        };
        let wire = wire_profile(&model, &options).expect("resolves");
        assert_eq!(wire.model_field.as_deref(), Some("deployment"));
        assert!(wire.azure_params, "azure sends the sampling fields ungated");
        assert!(wire.api_key_header, "azure uses api-key");
        assert_eq!(
            wire.url.as_deref(),
            Some("https://res.openai.azure.com/openai/v1/responses?api-version=v1")
        );
    }

    fn test_model() -> Model {
        // The shared builder reads `model.input` for image support, so it must be present or the
        // request path panics before any Azure rule is reached. `cost` and the cache prices are
        // required members of a model, so they are spelled out rather than defaulted.
        let text = r#"{"id":"gpt-5","name":"gpt-5","provider":"azure",
            "api":"azure-openai-responses",
            "baseUrl":"https://res.openai.azure.com/openai/v1","contextWindow":400000,
            "maxTokens":128000,"reasoning":false,"input":["text"],
            "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}}"#;
        serde_json::from_str(text).expect("model parses")
    }
}
