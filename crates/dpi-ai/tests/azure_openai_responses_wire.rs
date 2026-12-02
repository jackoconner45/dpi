// The Azure request, against the sentence measured from the original.
//
// `api/azure-openai-responses.ts` driven with this exact model, context and options produced:
//
//   URL      https://res.openai.azure.com/openai/v1/responses?api-version=v1
//   headers  accept, api-key, content-type, user-agent, x-stainless-{arch,lang,os,
//            package-version,retry-count,runtime,runtime-version}
//   body     the literal below, byte for byte
//
// Each assertion is one thing I had wrong before measuring, so tampering any of them fails:
//   * the `?api-version=` query, which the plain adapter never sends;
//   * `api-key` present and `authorization` absent;
//   * no `session-id`/`x-client-request-id`, which the plain adapter would add for this session;
//   * `max_output_tokens` and `temperature`, which plain omits for this model's compat;
//   * `"strict":false` on the tool, from Azure's `supportsStrictMode ?? true`;
//   * the member order, `model` first and `include` last.
//
// These are exactly the differences my first attempt got wrong: I assumed Azure varied only in
// member order and wrote a reordering pass, and five measured facts contradicted it.

use std::sync::Arc;

use dpi_ai::azure_openai_config::AzureEndpointOptions;
use dpi_ai::azure_openai_responses as azure;
use dpi_ai::clock::FixedClock;
use dpi_ai::http::NoHttpClient;
use dpi_ai::openai_responses::{OpenAIResponsesRequest, WireProfile};
use dpi_ai_core::{Context, Model, OpenAIResponsesOptions, RequestHooks, Runtime};

const EXPECTED_URL: &str = "https://res.openai.azure.com/openai/v1/responses?api-version=v1";

const EXPECTED_BODY: &str = concat!(
    r#"{"model":"gpt-5","input":[{"role":"developer","content":"sys"},"#,
    r#"{"role":"user","content":[{"type":"input_text","text":"Hi"}]}],"#,
    r#""stream":true,"prompt_cache_key":"s1","store":false,"#,
    r#""max_output_tokens":100,"temperature":0.5,"#,
    r#""tools":[{"type":"function","name":"read","description":"r","#,
    r#""parameters":{"type":"object","properties":{}},"strict":false}],"#,
    r#""tool_choice":"auto","reasoning":{"effort":"medium","summary":"auto"},"#,
    r#""include":["reasoning.encrypted_content"]}"#
);

/// The header names the original sent, as a set. The SDK builds a `Headers`, so the record is
/// sorted there and insertion-ordered here; the set is the contract.
const EXPECTED_HEADERS_SORTED: &[&str] = &[
    "accept",
    "api-key",
    "content-type",
    "user-agent",
    "x-stainless-arch",
    "x-stainless-lang",
    "x-stainless-os",
    "x-stainless-package-version",
    "x-stainless-retry-count",
    "x-stainless-runtime",
    "x-stainless-runtime-version",
];

fn model() -> Model {
    let text = r#"{"id":"gpt-5","name":"GPT-5","provider":"azure",
        "api":"azure-openai-responses",
        "baseUrl":"https://res.openai.azure.com/openai/v1",
        "reasoning":true,"input":["text"],
        "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0},
        "contextWindow":400000,"maxTokens":128000,
        "thinkingLevelMap":{"off":"none","medium":"medium"}}"#;
    serde_json::from_str(text).expect("model parses")
}

fn context() -> Context {
    let text = r#"{"messages":[
        {"role":"system","content":"sys","timestamp":1700000000000,
         "toolsAdded":[{"name":"read","description":"r",
           "parameters":{"type":"object","properties":{}}}]},
        {"role":"user","content":"Hi","timestamp":1700000000000}]}"#;
    serde_json::from_str(text).expect("context parses")
}

fn options() -> OpenAIResponsesOptions {
    let text = r#"{"apiKey":"k","sessionId":"s1","reasoningEffort":"medium",
        "maxTokens":100,"temperature":0.5,"toolChoice":"auto"}"#;
    serde_json::from_str(text).expect("options parse")
}

fn request() -> OpenAIResponsesRequest {
    OpenAIResponsesRequest {
        http: Arc::new(NoHttpClient),
        clock: FixedClock::new(1731000000000.0).clock(),
        hooks: RequestHooks::default(),
        runtime: Some(Runtime::new("linux", "x64", Some(("node", "v26.7.0")))),
        wire: WireProfile::default(),
    }
}

fn built() -> dpi_ai::http::HttpRequest {
    let azure_options = azure::AzureOpenAIResponsesOptions {
        responses: OpenAIResponsesOptions::default(),
        endpoint: AzureEndpointOptions::default(),
    };
    azure::build_request(
        &model(),
        &context(),
        Some(&options()),
        &azure_options,
        &request(),
    )
    .expect("the request builds")
}

#[test]
fn the_url_carries_the_api_version_query() {
    assert_eq!(built().url, EXPECTED_URL);
}

#[test]
fn the_body_matches_the_original_byte_for_byte() {
    assert_eq!(built().body, EXPECTED_BODY);
}

#[test]
fn the_credential_is_api_key_and_never_authorization() {
    let request = built();
    assert_eq!(
        request.headers.get("api-key").map(String::as_str),
        Some("k")
    );
    assert!(
        request.headers.get("authorization").is_none(),
        "Azure sends api-key instead of a bearer token"
    );
}

#[test]
fn the_header_set_is_the_measured_one() {
    let request = built();
    let mut actual: Vec<&str> = request.headers.keys().collect();
    actual.sort_unstable();
    assert_eq!(actual, EXPECTED_HEADERS_SORTED);
}

#[test]
fn no_session_affinity_headers_are_sent() {
    let request = built();
    for name in ["session-id", "x-client-request-id", "x-session-id"] {
        assert!(
            request.headers.get(name).is_none(),
            "Azure sends no {name}, even with a session id"
        );
    }
}
