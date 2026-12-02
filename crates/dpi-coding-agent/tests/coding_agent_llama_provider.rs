// The oracle: the `llama.cpp` provider's catalog and auth against the original's recorded answers.
//
// `tools/suites/coding_agent_llama.mjs` imports the real `extensions/llama/provider.ts` and records what
// its two load-bearing halves decide:
//
//   * `provider.catalogs` - `setCatalog` over three router answers: loaded and sleeping models, a
//     decision model, presets under router autoload, and the failed and loading ones that must be left
//     out. What is compared is the whole `Model`, because that object is what a request is built from:
//     `baseUrl` (the inference URL), `maxTokens` (llama.cpp has no separate output cap), the thinking
//     level map, and `compat`.
//   * `provider.auth` - `check` and `resolve` over five credential and environment combinations. These
//     decide the endpoint a request goes to and the bearer token it carries.
//
// The catalog cases are the strongest part: they pin the four selectability rules, the context-window
// order, the decision-model split between chat and classifier models, and the `compat` object, none of
// which a reviewer can check by reading one function.
//
// Not covered here, and stated in the report: `refreshModels`' staged publish (the models store owns it),
// and the HTTP bytes of a stream, which are dpi-ai's openai-completions adapter and are recorded by
// `ai_openai_completions`. What this module contributes to those bytes is the model compared below.

use std::collections::BTreeMap;
use std::sync::Arc;

use dpi_ai::auth::{ApiKeyAuth, ApiKeyCredential, AuthContext, Signal};
use dpi_ai::clock::Clock;
use dpi_ai::http::NoHttpClient;
use dpi_ai::openai_completions_provider::AdapterContext;
use dpi_ai_core::JsonValue;
use serde_json::Value;

use dpi_coding_agent::extensions::llama::client::{
    LlamaArchitecture, LlamaMeta, LlamaModelInfo, LlamaModelState, llama_inference_url,
    normalize_llama_server_url,
};
use dpi_coding_agent::extensions::llama::provider::{
    DEFAULT_LLAMA_SERVER_URL, LLAMA_PROVIDER_ID, LlamaApiKeyAuth, create_llama_provider,
};

const FIXTURE: &str = include_str!("fixtures/coding_agent_llama.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("the llama fixture parses")
}

/// A JSON value with object keys sorted, so a comparison does not depend on key order.
fn sorted_json(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut sorted = serde_json::Map::new();
            for (key, value) in object {
                sorted.insert(key.clone(), sorted_json(value));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted_json).collect()),
        other => other.clone(),
    }
}

/// The catalog entry the fixture records, read back into the client's type.
fn model_of(value: &Value) -> LlamaModelInfo {
    LlamaModelInfo {
        id: value["id"].as_str().expect("an id").to_owned(),
        aliases: None,
        status: LlamaModelState {
            value: serde_json::from_value(value["status"]["value"].clone()).expect("a status"),
            args: value["status"]["args"].as_array().map(|args| {
                args.iter()
                    .map(|arg| arg.as_str().unwrap_or_default().to_owned())
                    .collect()
            }),
            failed: value["status"]["failed"].as_bool(),
            exit_code: value["status"]["exitCode"].as_i64(),
            progress: None,
        },
        architecture: value
            .get("architecture")
            .filter(|entry| !entry.is_null())
            .map(|entry| LlamaArchitecture {
                input_modalities: entry["input_modalities"].as_array().map(|modalities| {
                    modalities
                        .iter()
                        .map(|modality| modality.as_str().unwrap_or_default().to_owned())
                        .collect()
                }),
                output_modalities: entry["output_modalities"].as_array().map(|modalities| {
                    modalities
                        .iter()
                        .map(|modality| modality.as_str().unwrap_or_default().to_owned())
                        .collect()
                }),
            }),
        source: value["source"].as_str().map(str::to_owned),
        meta: value
            .get("meta")
            .filter(|entry| !entry.is_null())
            .map(|entry| LlamaMeta {
                n_ctx: entry["n_ctx"].as_f64(),
                n_ctx_train: entry["n_ctx_train"].as_f64(),
                size: None,
                ftype: None,
            }),
    }
}

/// A provider over an adapter that never sends anything: the catalog and auth need no HTTP client.
fn provider() -> dpi_coding_agent::extensions::llama::provider::LlamaProviderController {
    create_llama_provider(Arc::new(AdapterContext {
        http: Arc::new(NoHttpClient),
        clock: Clock::host(),
        hooks: dpi_ai_core::RequestHooks::default(),
        runtime: None,
    }))
}

#[test]
fn the_provider_identity_matches_the_original() {
    let data = fixture();
    let info = &data["provider"]["info"];
    let provider = provider();
    let built = provider
        .provider()
        .expect("a provider with an api implementation");
    assert_eq!(built.id, info["id"].as_str().expect("an id"));
    assert_eq!(built.name, info["name"].as_str().expect("a name"));
    assert_eq!(
        provider
            .auth()
            .api_key
            .as_ref()
            .map(|auth| auth.name().to_owned()),
        info["authName"].as_str().map(str::to_owned)
    );
    assert_eq!(
        info["constants"]["id"].as_str().expect("a constant"),
        LLAMA_PROVIDER_ID
    );
    assert_eq!(
        info["constants"]["defaultUrl"]
            .as_str()
            .expect("a constant"),
        DEFAULT_LLAMA_SERVER_URL
    );
    // The original's provider object carries `baseUrl`; the port's `Provider` has no such member, so the
    // value it would hold is the inference URL of the default server.
    assert_eq!(
        llama_inference_url(DEFAULT_LLAMA_SERVER_URL).expect("a valid default URL"),
        info["baseUrl"].as_str().expect("a base URL")
    );
}

#[test]
fn every_catalog_matches_the_original() {
    let data = fixture();
    for case in data["provider"]["catalogs"]
        .as_array()
        .expect("catalogs")
        .iter()
    {
        let provider = provider();
        let catalog: Vec<LlamaModelInfo> = case["input"]["catalog"]
            .as_array()
            .expect("catalog")
            .iter()
            .map(model_of)
            .collect();
        let server_url =
            normalize_llama_server_url(case["input"]["serverUrl"].as_str().expect("a URL"))
                .expect("a valid URL");
        provider
            .set_catalog(
                &catalog,
                &server_url,
                case["input"]["routerAutoload"].as_bool().unwrap_or(false),
            )
            .expect("the catalog builds");
        let models = serde_json::to_value(provider.models()).expect("models are JSON");
        assert_eq!(
            sorted_json(&models),
            sorted_json(&case["models"]),
            "catalog / {} chat models",
            case["name"].as_str().unwrap_or_default()
        );
        let all = serde_json::to_value(provider.all_models()).expect("models are JSON");
        assert_eq!(
            sorted_json(&all),
            sorted_json(&case["allModels"]),
            "catalog / {} all models",
            case["name"].as_str().unwrap_or_default()
        );
    }
}

/// The environment the fixture's auth cases read.
struct FixedEnvironment(BTreeMap<String, String>);

#[async_trait::async_trait]
impl AuthContext for FixedEnvironment {
    async fn env(&self, name: &str) -> Option<String> {
        self.0.get(name).cloned()
    }
    async fn file_exists(&self, _path: &str) -> bool {
        false
    }
}

fn environment_of(value: &Value) -> FixedEnvironment {
    FixedEnvironment(
        value
            .as_object()
            .expect("an environment")
            .iter()
            .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_owned())))
            .collect(),
    )
}

#[tokio::test]
async fn every_auth_case_matches_the_original() {
    let data = fixture();
    let auth = LlamaApiKeyAuth { fetch: None };
    for case in data["provider"]["auth"].as_array().expect("auth") {
        let credential: Option<ApiKeyCredential> = case["credential"]
            .as_object()
            .map(|_| serde_json::from_value(case["credential"].clone()).expect("a credential"));
        let environment = environment_of(&case["environment"]);
        let signal = Signal::new(None);
        let checked = auth
            .check(&environment, credential.as_ref(), &signal)
            .await
            .expect("check does not fail");
        let checked = checked
            .map(|check| serde_json::to_value(check).expect("a check is JSON"))
            .unwrap_or(Value::Null);
        assert_eq!(
            sorted_json(&checked),
            sorted_json(&case["check"]),
            "auth / {} check",
            case["name"].as_str().unwrap_or_default()
        );
        let resolved = auth
            .resolve(&environment, credential.as_ref(), &signal)
            .await
            .expect("resolve does not fail");
        let resolved = resolved
            .map(|result| serde_json::to_value(result).expect("a result is JSON"))
            .unwrap_or(Value::Null);
        assert_eq!(
            sorted_json(&resolved),
            sorted_json(&case["resolve"]),
            "auth / {} resolve",
            case["name"].as_str().unwrap_or_default()
        );
    }
}

/// The unsanitized URL a credential carries is normalized, which is what stops `/v1/v1`.
#[test]
fn a_credential_url_is_normalized() {
    let credential: ApiKeyCredential = serde_json::from_value(serde_json::json!({
        "type": "api_key",
        "env": { "LLAMA_BASE_URL": "http://stored:9931/v1/" }
    }))
    .expect("a credential");
    assert_eq!(
        dpi_coding_agent::extensions::llama::provider::credential_server_url(Some(&credential))
            .as_deref(),
        Some("http://stored:9931")
    );
}

/// A model type this build does not know is not a classifier of this provider's.
#[test]
fn a_chat_model_is_not_a_llama_classifier_model() {
    let data = fixture();
    let case = data["provider"]["catalogs"]
        .as_array()
        .expect("catalogs")
        .iter()
        .find(|case| case["name"] == "decision-models")
        .expect("the decision catalog");
    let judge = case["allModels"]
        .as_array()
        .expect("all models")
        .iter()
        .find(|model| model["id"] == "judge")
        .expect("the decision-only model");
    assert_eq!(
        judge["type"].as_str(),
        Some("classifier"),
        "a decision-only model is a classifier: {judge}"
    );
    assert_eq!(
        JsonValue::from(judge["api"].clone()).to_json_text(),
        "\"typesafe-system-one\""
    );
    let judge_chat = case["allModels"]
        .as_array()
        .expect("all models")
        .iter()
        .find(|model| model["id"] == "judge-chat")
        .expect("the decision-and-text model");
    assert_eq!(
        judge_chat["api"].as_str(),
        Some("openai-completions"),
        "a decision model that also produces text is a chat model"
    );
}

/// `DEFAULT_LLAMA_SERVER_URL` is a server URL, not an inference URL.
#[test]
fn the_default_url_is_a_server_url() {
    assert_eq!(
        normalize_llama_server_url(DEFAULT_LLAMA_SERVER_URL).as_deref(),
        Ok(DEFAULT_LLAMA_SERVER_URL)
    );
}
