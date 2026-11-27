// The Azure OpenAI Responses adapter: `api/azure-openai-responses.ts`.
//
// Azure serves the same Responses wire as `openai-responses`, so this adapter is a wrapper, not a
// second implementation: it reuses [`crate::openai_responses::stream`] and overrides exactly the
// three things Azure changes, each measured against the original rather than inferred.
//
//   1. **The URL.** `<base>/responses?api-version=<version>`, where the base comes from
//      [`crate::azure_openai_config::resolve_azure_config`]. The plain adapter appends `/responses`
//      to `model.baseUrl`; Azure also appends the api-version query, which the SDK does.
//   2. **The credential header.** `api-key: <key>` instead of `authorization: Bearer <key>`. This is
//      the difference that makes an Azure request fail outright against the OpenAI endpoint.
//   3. **The body order.** Azure's `buildParams` declares `model, input, stream, prompt_cache_key,
//      store`, where `openai-responses` declares `model, input, stream, prompt_cache_key,
//      prompt_cache_retention, prompt_cache_options, store, ...`. Member order is the tested
//      contract for this port, so the Azure order is asserted separately.
//
// Everything else - the input item rendering, tool conversion, the `response.*` event machine,
// usage, cost and stop reasons - is the shared implementation, because it is the same code in the
// original too (`processResponsesStream` from `openai-responses-shared.ts`).
//
// Measured, for `model.baseUrl = "https://res.openai.azure.com/openai/v1"` and `sessionId = "s1"`:
//
//     URL      https://res.openai.azure.com/openai/v1/responses?api-version=v1
//     headers  accept, api-key, content-type, user-agent, x-stainless-*
//     body     {"model":…,"input":…,"stream":true,"prompt_cache_key":"s1","store":false}
//
// The deployment name replaces the model id in the body, resolved by
// [`crate::azure_openai_config::resolve_deployment_name`].

use crate::azure_openai_config::{
    AzureConfig, AzureEndpointOptions, resolve_azure_config, resolve_deployment_name,
};
use crate::openai_responses::OpenAIResponsesRequest;
use pi_ai_core::OpenAIResponsesOptions;
use pi_ai_core::stream::AssistantMessageEventStream;
use pi_ai_core::{Context, Model};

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
pub fn deployment_for(model: &Model, options: &AzureOpenAIResponsesOptions<'_>) -> String {
    resolve_deployment_name(&model.id, &options.endpoint)
}

/// The request URL: the resolved base, `/responses`, and the api-version query.
///
/// The base has no trailing slash after [`crate::azure_openai_config::normalize_azure_base_url`],
/// so one separator is appended rather than the SDK's conditional one.
pub fn request_url(config: &AzureConfig) -> String {
    format!(
        "{}/responses?api-version={}",
        config.base_url, config.api_version
    )
}

/// The credential header Azure expects, which is the plain adapter's bearer header replaced.
///
/// Returns the header pair so a caller can assert it without building a whole request.
pub fn credential_header(api_key: &str) -> (&'static str, String) {
    ("api-key", api_key.to_string())
}

/// Whether a request carries a key at all, which the original checks before doing anything.
pub fn require_api_key<'a>(api_key: Option<&'a str>, provider: &str) -> Result<&'a str, String> {
    api_key.ok_or_else(|| format!("No API key for provider: {provider}"))
}

/// `stream`: the shared Responses stream, in the Azure body member order.
///
/// The body-order difference is applied by [`azure_body`] on the caller's `on_payload` hook, so this
/// entry point stays the shared one and the ordering lives in a function that can be tested on its
/// own.
pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<&OpenAIResponsesOptions>,
    request: &OpenAIResponsesRequest,
) -> AssistantMessageEventStream {
    crate::openai_responses::stream(model, context, options, request)
}

/// Reorder a Responses body into Azure's declaration order.
///
/// The original's `buildParams` writes `model, input, stream, prompt_cache_key, store` and then the
/// optional fields in its own sequence. Only fields that are present are emitted, so this reorders
/// what exists rather than inserting anything.
#[must_use]
pub fn azure_body(body: &pi_ai_core::json::JsonObject) -> pi_ai_core::json::JsonObject {
    use pi_ai_core::json::JsonObject;
    // Azure's own declaration order first; anything else keeps its relative order after them.
    const AZURE_ORDER: &[&str] = &[
        "model",
        "input",
        "stream",
        "prompt_cache_key",
        "store",
        "max_output_tokens",
        "temperature",
        "tools",
        "tool_choice",
        "reasoning",
        "include",
    ];
    let mut ordered = JsonObject::new();
    for name in AZURE_ORDER {
        if let Some(value) = body.get(name) {
            ordered.insert(*name, value.clone());
        }
    }
    for (name, value) in body.iter() {
        if !AZURE_ORDER.contains(&name) {
            ordered.insert(name, value.clone());
        }
    }
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_ai_core::json::JsonValue;

    #[test]
    fn the_url_appends_the_deployment_path_and_api_version() {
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

    /// The full order, measured from the original with a reasoning model, a tool and every option
    /// set: `{"model","input","stream","prompt_cache_key","store","max_output_tokens",
    /// "temperature","tools","tool_choice","reasoning","include"}`.
    #[test]
    fn the_full_body_order_matches_the_original() {
        let text = r#"{"include":["x"],"reasoning":{},"tool_choice":"auto","tools":[],
            "temperature":0.5,"max_output_tokens":100,"store":false,"prompt_cache_key":"s1",
            "stream":true,"input":[],"model":"gpt-5"}"#;
        let parsed = JsonValue::parse(text).expect("parses");
        let pi_ai_core::json::JsonValue::Object(body) = parsed else {
            panic!("an object");
        };
        let ordered = azure_body(&body);
        let names: Vec<&str> = ordered.keys().collect();
        assert_eq!(
            names,
            vec![
                "model",
                "input",
                "stream",
                "prompt_cache_key",
                "store",
                "max_output_tokens",
                "temperature",
                "tools",
                "tool_choice",
                "reasoning",
                "include",
            ]
        );
    }

    #[test]
    fn the_body_is_reordered_into_the_azure_declaration_order() {
        let text = r#"{"store":false,"stream":true,"input":[],"model":"gpt-5"}"#;
        let parsed = JsonValue::parse(text).expect("parses");
        let pi_ai_core::json::JsonValue::Object(body) = parsed else {
            panic!("an object");
        };
        let ordered = azure_body(&body);
        let names: Vec<&str> = ordered.keys().collect();
        assert_eq!(names, vec!["model", "input", "stream", "store"]);
    }

    #[test]
    fn a_field_azure_does_not_name_keeps_its_place_after_the_ordered_ones() {
        let text = r#"{"custom":"x","model":"m"}"#;
        let parsed = JsonValue::parse(text).expect("parses");
        let pi_ai_core::json::JsonValue::Object(body) = parsed else {
            panic!("an object");
        };
        let ordered = azure_body(&body);
        let names: Vec<&str> = ordered.keys().collect();
        assert_eq!(names, vec!["model", "custom"]);
    }
}
