// Oracle for Radius's gateway configuration.
//
// `tools/suites/ai_radius_config.mjs` runs the real `providers/radius-config.ts` and records, per case:
// the normalised URL, the credential and the config the module accepts from it, the model lists it
// builds, and the error `loadRadiusGatewayConfig` reports. This replays each case through the port.
//
// Two comparisons are worth knowing about:
//
//   * **The model lists are compared as JSON values, not text.** A TypeScript object literal serialises
//     in the order its members were written (`{...model, api, provider, baseUrl}` puts the three at the
//     end), while these structs serialise in declaration order. Neither order reaches a wire format -
//     models are not sent anywhere - so the values are what is compared.
//   * **A body that is not JSON differs by design.** The original's `await response.json()` throws
//     V8's `Unexpected token 'o', "not json" is not valid JSON`; a Rust reader's message cannot be made
//     to match, so the port reports the crate's standard malformed-body message. That case asserts the
//     difference rather than hiding it.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai::auth::OAuthCredential;
use dpi_ai::headers::Headers;
use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai::radius_config::{
    get_radius_all_models_from_config, get_radius_credential_config, get_radius_models,
    get_radius_models_from_config, load_radius_gateway_config, normalize_radius_gateway_url,
};
use serde_json::Value;
use tokio::sync::mpsc;

fn fixture() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/radius_config.json"
    );
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read fixture: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse fixture: {error}"))
}

struct ScriptedClient {
    status: u16,
    body: String,
    sent: Mutex<Vec<HttpRequest>>,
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

fn credential(value: &Value) -> OAuthCredential {
    serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("credential: {error}"))
}

#[test]
fn the_recorded_url_normalisations_match() {
    let data = fixture();
    for case in data["urls"].as_array().expect("urls") {
        let value = case["value"].as_str().expect("value");
        assert_eq!(
            normalize_radius_gateway_url(value),
            case["normalized"].as_str().expect("normalized"),
            "{value}"
        );
    }
}

#[test]
fn the_recorded_credential_configs_and_model_lists_match() {
    let data = fixture();
    for case in data["credentials"].as_array().expect("credentials") {
        let name = case["name"].as_str().expect("name");
        let stored = credential(&case["credential"]);
        let config = get_radius_credential_config(Some(&stored));
        assert_eq!(
            config
                .as_ref()
                .map(|config| serde_json::to_value(config).expect("config serialises")),
            // The fixture records `null` for "no config at all"; a config is always an object.
            case["config"].as_object().map(|_| case["config"].clone()),
            "{name}: config"
        );
        let Some(config) = config else {
            assert!(case["models"].is_null(), "{name}: no config, no models");
            continue;
        };
        assert_eq!(
            serde_json::to_value(get_radius_models_from_config("radius", &config))
                .expect("models serialise"),
            case["models"],
            "{name}: models"
        );
        assert_eq!(
            serde_json::to_value(get_radius_all_models_from_config("radius", &config))
                .expect("models serialise"),
            case["allModels"],
            "{name}: all models"
        );
        assert_eq!(
            get_radius_models("radius", Some(&stored)).len(),
            case["fromCredential"].as_u64().expect("count") as usize,
            "{name}: models from the credential"
        );
    }
    // No credential at all is no config, not a failure.
    assert!(get_radius_credential_config(None).is_none());
    assert!(get_radius_models("radius", None).is_empty());
}

#[tokio::test]
async fn the_recorded_loads_match() {
    let data = fixture();
    let loads = data["loads"].as_object().expect("loads");
    for (name, case) in loads {
        #[allow(clippy::cast_possible_truncation)]
        let status = case["responseStatus"].as_u64().expect("responseStatus") as u16;
        let body = case["replyText"].as_str().expect("replyText").to_string();
        let client = Arc::new(ScriptedClient {
            status,
            body,
            sent: Mutex::new(Vec::new()),
        });
        let gateway = case["gateway"].as_str().expect("gateway");
        let loaded = load_radius_gateway_config(gateway, Some("k"), client.as_ref()).await;

        let sent = client.sent.lock().expect("not poisoned").clone();
        assert_eq!(sent.len(), 1, "{name}: request count");
        assert_eq!(
            sent[0].url,
            case["request"]["url"].as_str().expect("url"),
            "{name}: url"
        );
        assert_eq!(
            sent[0].method,
            case["request"]["method"].as_str().expect("method"),
            "{name}: method"
        );
        let mut headers: Vec<(String, String)> = sent[0]
            .headers
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
            .collect();
        headers.sort();
        let mut recorded: Vec<(String, String)> = case["request"]["headers"]
            .as_object()
            .expect("headers")
            .iter()
            .map(|(name, value)| {
                (
                    name.to_ascii_lowercase(),
                    value.as_str().expect("value").to_string(),
                )
            })
            .collect();
        recorded.sort();
        assert_eq!(headers, recorded, "{name}: headers");

        match loaded {
            Ok(config) => assert_eq!(
                serde_json::to_value(&config).expect("config serialises"),
                case["config"],
                "{name}: config"
            ),
            Err(error) => {
                let recorded_error = case["error"].as_str().expect("error");
                if name == "garbage_body" {
                    // Documented difference: the original reports V8's JSON parse message.
                    assert!(
                        recorded_error.starts_with("Unexpected token"),
                        "{recorded_error}"
                    );
                    assert_eq!(error, "Error reading response: malformed JSON.");
                } else {
                    assert_eq!(error, recorded_error, "{name}: error");
                }
            }
        }
    }
}
