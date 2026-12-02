// Oracle for the image-generation surface.
//
// `tools/suites/ai_images.mjs` records, from the real TypeScript: the image-api registry's decisions,
// and one full request/response per scenario through `api/openrouter-images.ts` with a scripted
// `fetch`. This replays each scenario through the port and compares the request (URL, header set,
// body text) and the `AssistantImages` it reports.
//
// Three recorded details decide how the comparison is written:
//
//   * **The body's member order is `buildParams`'s declaration order**, so the body is compared as
//     text against the fixture's `bodyText`, never as a parsed object.
//   * **The SDK's `x-stainless-*` headers describe the SDK, not the request.** They are recorded
//     separately (`sdkHeaderNames`) and compared as a set, exactly as the OpenAI oracle does.
//   * **`totalFromProvider` is written as `false` by the original and omitted by this crate.**
//     `dpi-ai-core`'s `UsageCost` documents that: absent also means false, so only `true` is written.
//     The comparison drops an explicit `false` rather than pretending the difference is not there.
//
// Not covered: `image-models.ts`, whose `models.generated.ts` catalog reads a gitignored
// `providers/data/*.json` that is absent from this checkout, so the suite cannot import the module.
// The lookup algorithm is covered by `src/images/image_models.rs`'s own tests instead.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai::headers::Headers;
use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai::images::{
    ImagesOptions, ImagesRequest, generate_images, get_images_api_provider, registered_images_apis,
};
use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::{ImageModel, RequestHooks, Runtime};
use serde_json::Value;
use tokio::sync::mpsc;

fn fixture() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/images.json");
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

/// The platform description the recorded `User-Agent` was built from.
fn runtime() -> Runtime {
    Runtime::new("linux", "x64", Some(("node", "v26.7.0")))
}

/// A client that answers with one scripted reply and records what it was sent.
struct ScriptedClient {
    status: u16,
    body: String,
    sent: Mutex<Vec<HttpRequest>>,
}

impl ScriptedClient {
    fn new(status: u16, body: &str) -> Arc<Self> {
        Arc::new(Self {
            status,
            body: body.to_string(),
            sent: Mutex::new(Vec::new()),
        })
    }

    fn sent(&self) -> Vec<HttpRequest> {
        self.sent.lock().expect("not poisoned").clone()
    }
}

#[async_trait]
impl HttpClient for ScriptedClient {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.sent.lock().expect("not poisoned").push(request);
        let (sender, receiver) = mpsc::channel(1);
        let body = self.body.clone().into_bytes();
        tokio::spawn(async move {
            let _ = sender.send(Ok(body)).await;
        });
        Ok(HttpResponse {
            status: self.status,
            status_text: String::new(),
            headers: Headers::new(),
            body: BodyStream::from(receiver),
        })
    }
}

fn model(value: &Value) -> ImageModel {
    serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("model: {error}"))
}

fn options(value: &Value) -> ImagesOptions {
    serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("options: {error}"))
}

/// The scripted reply a scenario received, as the status and body text the port sends back.
fn scenario_reply(case: &Value) -> (u16, String) {
    let status = case["responseStatus"].as_u64().expect("responseStatus");
    #[allow(clippy::cast_possible_truncation)]
    let status = status as u16;
    (
        status,
        case["replyText"].as_str().expect("replyText").to_string(),
    )
}

/// An expected result with the one documented difference removed.
fn expected_result(case: &Value) -> Value {
    let mut result = case["result"].clone();
    if let Some(cost) = result
        .get_mut("usage")
        .and_then(|usage| usage.get_mut("cost"))
        .and_then(Value::as_object_mut)
    {
        // The original writes `totalFromProvider: false`; `UsageCost` omits a `false`.
        if cost.get("totalFromProvider") == Some(&Value::Bool(false)) {
            cost.remove("totalFromProvider");
        }
    }
    result
}

fn context_of(case: &Value) -> dpi_ai_core::ImagesContext {
    serde_json::from_value(case["context"].clone())
        .unwrap_or_else(|error| panic!("context: {error}"))
}

/// The runs, in one async test so the registry is in the state the fixture recorded.
#[tokio::test]
async fn the_recorded_image_scenarios_match() {
    let data = fixture();
    // The suite's `import images.ts` side effect, which Rust spells explicitly.
    dpi_ai::images::register_built_in_images_api_providers();

    // The registry decisions: `images.ts` registers its built-in on import, and only that one.
    for entry in data["registered"].as_array().expect("registered") {
        let api = entry["api"].as_str().expect("api");
        let expected = entry["registered"].as_bool().expect("registered flag");
        assert_eq!(
            get_images_api_provider(&dpi_ai_core::ImageApi::from(api)).is_some(),
            expected,
            "registry state for {api}"
        );
    }
    assert!(
        registered_images_apis()
            .iter()
            .any(|api| api.as_str() == "openrouter-images"),
        "the built-in adapter is registered"
    );

    for (name, case) in data["scenarios"].as_object().expect("scenarios") {
        let (status, reply_text) = scenario_reply(case);
        let client = ScriptedClient::new(status, &reply_text);
        let scenario_model = model(&case["model"]);
        let mut request =
            ImagesRequest::new(client.clone(), data["fixedNow"].as_f64().expect("now"));
        request.runtime = Some(runtime());
        if name == "payload_replaced" {
            // The suite's replacement keeps the body and adds two members, in that order.
            request.hooks = RequestHooks {
                on_payload: Some(Arc::new(|payload: &JsonObject| {
                    let mut next = payload.clone();
                    next.insert("extra", JsonValue::from("added"));
                    next.insert("size", JsonValue::from("4K"));
                    Some(next)
                })),
                ..RequestHooks::default()
            };
        }
        let scenario_options = options(&case["options"]);
        let result = generate_images(
            &scenario_model,
            &context_of(case),
            Some(&scenario_options),
            &request,
        )
        .await
        .unwrap_or_else(|error| panic!("{name}: refused: {error}"));

        let sent = client.sent();
        match case["request"].as_object() {
            None => assert!(sent.is_empty(), "{name}: a request was sent where none was"),
            Some(recorded) => {
                let recorded = Value::Object(recorded.clone());
                assert_eq!(sent.len(), 1, "{name}: request count");
                assert_request(name, &sent[0], &recorded);
            }
        }
        assert_eq!(
            serde_json::to_value(&result).expect("result serialises"),
            expected_result(case),
            "{name}: result"
        );
    }
}

fn assert_request(name: &str, request: &HttpRequest, recorded: &Value) {
    assert_eq!(
        request.url,
        recorded["url"].as_str().expect("url"),
        "{name}: url"
    );
    assert_eq!(
        request.method,
        recorded["method"].as_str().expect("method"),
        "{name}: method"
    );
    assert_eq!(
        request.body,
        recorded["bodyText"].as_str().expect("bodyText"),
        "{name}: body"
    );

    // The SDK's own headers, as a set: the fixture records the names, the port produces the values
    // from the caller's runtime.
    let mut sdk_names = Vec::new();
    let mut request_headers = Vec::new();
    for (name, value) in request.headers.iter() {
        if name.to_ascii_lowercase().starts_with("x-stainless-") {
            sdk_names.push(name.to_ascii_lowercase());
        } else {
            request_headers.push((name.to_ascii_lowercase(), value.clone()));
        }
    }
    sdk_names.sort();
    request_headers.sort();
    let mut recorded_sdk: Vec<String> = recorded["sdkHeaderNames"]
        .as_array()
        .expect("sdkHeaderNames")
        .iter()
        .map(|name| name.as_str().expect("name").to_string())
        .collect();
    recorded_sdk.sort();
    assert_eq!(sdk_names, recorded_sdk, "{name}: sdk header set");

    let recorded_headers: Vec<(String, String)> = recorded["headers"]
        .as_object()
        .expect("headers")
        .iter()
        .map(|(key, value)| (key.clone(), value.as_str().expect("value").to_string()))
        .collect();
    assert_eq!(request_headers, recorded_headers, "{name}: headers");
}

/// The two dispatch refusals, recorded verbatim from the original.
#[tokio::test]
async fn the_dispatch_refusals_are_the_recorded_ones() {
    let data = fixture();
    let base_model = model(&data["model"]);
    let client = ScriptedClient::new(200, "{}");
    let request = ImagesRequest::new(client.clone(), data["fixedNow"].as_f64().expect("now"));

    let unknown = ImageModel {
        api: dpi_ai_core::ImageApi::from("custom-images"),
        ..base_model.clone()
    };
    let error = generate_images(
        &unknown,
        &dpi_ai_core::ImagesContext::default(),
        None,
        &request,
    )
    .await
    .expect_err("refuses");
    assert_eq!(
        error,
        data["refusals"]["noProvider"].as_str().expect("noProvider")
    );

    // The registration's own check: a model whose api is not the one it was registered for.
    let provider = get_images_api_provider(&dpi_ai_core::ImageApi::from("openrouter-images"))
        .expect("registered");
    let mismatched = ImageModel {
        api: dpi_ai_core::ImageApi::from("other-images"),
        ..base_model
    };
    let error = provider
        .generate_images
        .generate_images(
            &mismatched,
            &dpi_ai_core::ImagesContext::default(),
            None,
            &request,
        )
        .await
        .expect_err("refuses");
    assert_eq!(
        error,
        data["refusals"]["mismatchedApi"]
            .as_str()
            .expect("mismatchedApi")
    );
    assert!(client.sent().is_empty(), "neither refusal sent a request");
}

/// The registry's own state after this file's first test: `registered` is the whole set the original
/// has after importing `images.ts`, plus nothing else.
#[test]
fn only_the_builtin_image_api_is_registered() {
    dpi_ai::images::register_built_in_images_api_providers();
    let apis: Vec<String> = registered_images_apis()
        .iter()
        .map(|api| api.as_str().to_string())
        .collect();
    assert_eq!(apis, vec!["openrouter-images".to_string()]);
}

/// The facade's image path: `Models.generateImages` over the real adapter.
///
/// The original resolves auth (`applyAuth`), requires the provider's `generateImages` member, and turns
/// every failure into an `imageErrorResult`. These pin the four outcomes a caller can see: a resolved
/// key reaching the request, an unknown provider, a provider without the member, and an unconfigured
/// provider - plus the composed members winning over the caller's own options.
mod facade {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use dpi_ai::apply_auth::CallerOptions;
    use dpi_ai::auth::{
        ApiKeyAuth, AuthContext, AuthResult, EmptyAuthContext, InMemoryCredentialStore,
        ProviderAuth, Signal,
    };
    use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
    use dpi_ai::images::request::ImagesRequest;
    use dpi_ai::images::{RegistryImages, register_built_in_images_api_providers};
    use dpi_ai::models_facade::{FacadeDeps, FacadeProvider, generate_images};
    use dpi_ai_core::json::JsonObject;
    use dpi_ai_core::{AssistantImages, ImageModel, ImagesContext, ImagesStopReason, Runtime};
    use serde_json::Value;
    use tokio::sync::mpsc;

    struct KeyAuth;

    #[async_trait]
    impl ApiKeyAuth for KeyAuth {
        fn name(&self) -> &str {
            "fake"
        }

        async fn resolve(
            &self,
            _ctx: &dyn AuthContext,
            _credential: Option<&dpi_ai::auth::ApiKeyCredential>,
            _signal: &Signal,
        ) -> Result<Option<AuthResult>, dpi_ai::auth::ModelsError> {
            Ok(Some(AuthResult {
                auth: dpi_ai::auth::ModelAuth {
                    api_key: Some("resolved".to_string()),
                    base_url: Some("https://auth-base/v1".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            }))
        }
    }

    struct RecordingClient {
        sent: Mutex<Vec<HttpRequest>>,
    }

    #[async_trait]
    impl HttpClient for RecordingClient {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
            self.sent.lock().expect("not poisoned").push(request);
            let (sender, receiver) = mpsc::channel(1);
            tokio::spawn(async move {
                let _ = sender.send(Ok(b"{\"id\":\"gen-facade\"}".to_vec())).await;
            });
            Ok(HttpResponse {
                status: 200,
                status_text: String::new(),
                headers: dpi_ai::headers::Headers::new(),
                body: BodyStream::from(receiver),
            })
        }
    }

    fn model(provider: &str) -> ImageModel {
        serde_json::from_str(&format!(
            r#"{{"type":"image","id":"google/gemini-2.5-flash-image","name":"Gemini",
                "api":"openrouter-images","provider":"{provider}",
                "baseUrl":"https://openrouter.ai/api/v1","input":["text"],
                "cost":{{"input":1,"output":2,"cacheRead":0,"cacheWrite":0}},
                "output":["image"]}}"#
        ))
        .expect("model")
    }

    fn deps(provider: FacadeProvider) -> FacadeDeps {
        let provider = Arc::new(provider);
        FacadeDeps {
            provider: Arc::new(move |id: &str| {
                if id == provider.id.as_str() {
                    Some(Arc::clone(&provider))
                } else {
                    None
                }
            }),
            credentials: Arc::new(InMemoryCredentialStore::new()),
            auth_context: Arc::new(EmptyAuthContext),
            identity: None,
        }
    }

    fn provider(id: &str, auth: ProviderAuth) -> FacadeProvider {
        FacadeProvider::from_functions(
            id,
            auth,
            dpi_ai::models_facade::FunctionDispatch {
                stream: None,
                stream_simple: None,
            },
        )
    }

    fn key_auth(auth: Box<dyn ApiKeyAuth>) -> ProviderAuth {
        ProviderAuth {
            api_key: Some(Arc::from(auth)),
            oauth: None,
        }
    }

    fn request(client: Arc<RecordingClient>) -> ImagesRequest {
        ImagesRequest {
            http: client,
            hooks: dpi_ai_core::RequestHooks::default(),
            runtime: Some(Runtime::new("linux", "x64", Some(("node", "v26.7.0")))),
            timestamp: 1731000000000.0,
        }
    }

    /// A resolved key and base URL reach the adapter and the request; the caller's own option members
    /// travel with them.
    #[tokio::test]
    async fn a_resolved_key_and_base_url_reach_the_request() {
        register_built_in_images_api_providers();
        let client = Arc::new(RecordingClient {
            sent: Mutex::new(Vec::new()),
        });
        let deps = deps(provider("openrouter", key_auth(Box::new(KeyAuth))));
        let mut provider_options = JsonObject::new();
        provider_options.insert("aspectRatio", dpi_ai_core::JsonValue::from("1:1"));
        let result = generate_images(
            &model("openrouter"),
            &ImagesContext::default(),
            &CallerOptions {
                provider_options: Some(provider_options),
                ..CallerOptions::default()
            },
            &deps,
            Some(&RegistryImages),
            &request(Arc::clone(&client)),
        )
        .await;
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
        assert_eq!(result.response_id.as_deref(), Some("gen-facade"));

        let sent = client.sent.lock().expect("not poisoned").clone();
        assert_eq!(sent.len(), 1, "one request");
        assert_eq!(sent[0].url, "https://auth-base/v1/chat/completions");
        assert_eq!(
            sent[0].headers.get("authorization").map(String::as_str),
            Some("Bearer resolved"),
            "the resolved key, not the caller's absent one"
        );
        let body: Value = serde_json::from_str(&sent[0].body).expect("body");
        assert_eq!(body["image_config"]["aspect_ratio"], "1:1");
    }

    /// An unknown provider, a provider without the member, and an unconfigured provider each report an
    /// error result rather than throwing.
    #[tokio::test]
    async fn every_failure_is_an_error_result() {
        register_built_in_images_api_providers();
        let client = Arc::new(RecordingClient {
            sent: Mutex::new(Vec::new()),
        });
        let missing_key: AssistantImages = generate_images(
            &model("openrouter"),
            &ImagesContext::default(),
            &CallerOptions::default(),
            &deps(provider("openrouter", ProviderAuth::default())),
            Some(&RegistryImages),
            &request(Arc::clone(&client)),
        )
        .await;
        assert_eq!(missing_key.stop_reason, ImagesStopReason::Error);
        assert_eq!(
            missing_key.error_message.as_deref(),
            Some("Provider is not configured: openrouter")
        );

        let unknown = generate_images(
            &model("nope"),
            &ImagesContext::default(),
            &CallerOptions::default(),
            &deps(provider("openrouter", key_auth(Box::new(KeyAuth)))),
            Some(&RegistryImages),
            &request(Arc::clone(&client)),
        )
        .await;
        assert_eq!(
            unknown.error_message.as_deref(),
            Some("Unknown provider: nope")
        );

        let unsupported = generate_images(
            &model("openrouter"),
            &ImagesContext::default(),
            &CallerOptions::default(),
            &deps(provider("openrouter", key_auth(Box::new(KeyAuth)))),
            None,
            &request(Arc::clone(&client)),
        )
        .await;
        assert_eq!(
            unsupported.error_message.as_deref(),
            Some("Provider openrouter does not support image generation")
        );
        assert!(
            client.sent.lock().expect("not poisoned").is_empty(),
            "no failure sent a request"
        );
    }

    /// A provider whose images member has no implementation for the api says so, naming both.
    #[tokio::test]
    async fn a_missing_api_implementation_is_named() {
        let client = Arc::new(RecordingClient {
            sent: Mutex::new(Vec::new()),
        });
        let mut unsupported_api = model("openrouter");
        unsupported_api.api = dpi_ai_core::ImageApi::from("custom-images");
        let result = generate_images(
            &unsupported_api,
            &ImagesContext::default(),
            &CallerOptions::default(),
            &deps(provider("openrouter", key_auth(Box::new(KeyAuth)))),
            Some(&RegistryImages),
            &request(client),
        )
        .await;
        assert_eq!(
            result.error_message.as_deref(),
            Some(
                "Provider openrouter has no image generation implementation for \"custom-images\""
            )
        );
    }
}
