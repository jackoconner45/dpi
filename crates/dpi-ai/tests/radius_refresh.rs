// `radiusProvider`'s dynamic catalogue, through the `catalog_refresh` machinery.
//
// A Radius gateway describes its own models. The shipped baseline is for the default gateway only,
// so a custom gateway starts empty and fills from `refreshModels`: the offline phase restores a
// stored entry (none here), and the network phase fetches the gateway's `/v1/config` and replaces
// the baseline. This test drives that path with a scripted transport, so it can assert the URL and
// the resulting catalogue - the part a custom gateway would otherwise leave empty.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use dpi_ai::auth::{Credential, CredentialMutation, CredentialStore, InMemoryCredentialStore};
use dpi_ai::catalog_refresh::{
    ModelsRefreshOptions, RefreshDeps, RefreshGenerations, RefreshableProvider, refresh,
};
use dpi_ai::headers::Headers;
use dpi_ai::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use dpi_ai::models_store::InMemoryModelsStore;
use dpi_ai::providers_all::{BuiltinTransport, radius_provider};
use dpi_ai_core::json::JsonValue;

struct ConfigClient {
    sent: Mutex<Vec<HttpRequest>>,
}

#[async_trait]
impl HttpClient for ConfigClient {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.sent.lock().expect("not poisoned").push(request);
        let body = r#"{"baseUrl":"https://radius.test","models":[{"id":"m","name":"M",
            "reasoning":true,"input":["text"],
            "cost":{"input":1,"output":2,"cacheRead":0,"cacheWrite":0},
            "contextWindow":128000,"maxTokens":8192}],
            "classifiers":[{"id":"c","name":"C","input":["text"],
            "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":8000}]}"#;
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let bytes = body.as_bytes().to_vec();
        tokio::spawn(async move {
            sender.send(Ok(bytes)).await.ok();
        });
        Ok(HttpResponse {
            status: 200,
            status_text: "OK".to_string(),
            headers: Headers::new(),
            body: BodyStream::from(receiver),
        })
    }
}

struct SetCredential(Credential);

#[async_trait]
impl CredentialMutation for SetCredential {
    async fn apply(
        &self,
        _current: Option<Credential>,
    ) -> Result<Option<Credential>, dpi_ai::auth::ModelsError> {
        Ok(Some(self.0.clone()))
    }
}

/// A custom gateway starts empty and the network phase replaces that baseline with the config.
#[tokio::test]
async fn a_custom_gateway_fills_its_catalogue_from_the_config() {
    let client = Arc::new(ConfigClient {
        sent: Mutex::new(Vec::new()),
    });
    let transport = BuiltinTransport::new(client.clone());
    let provider = Arc::new(
        radius_provider(
            &transport,
            "radius-custom",
            "Radius Custom",
            "https://radius.test",
        )
        .expect("builds"),
    );
    assert!(
        provider.all_models().is_empty(),
        "a custom gateway has no shipped baseline"
    );

    let credentials = Arc::new(InMemoryCredentialStore::new());
    credentials
        .modify(
            "radius-custom",
            &SetCredential(Credential::ApiKey {
                key: Some("secret".to_string()),
                env: None,
                extra: Default::default(),
            }),
        )
        .await
        .expect("stores");
    let deps = RefreshDeps {
        store: Arc::new(Mutex::new(InMemoryModelsStore::new())),
        credentials,
        auth_context: Arc::new(dpi_ai::auth::EmptyAuthContext),
        generations: Arc::new(RefreshGenerations::new()),
    };
    let providers: Vec<Arc<dyn RefreshableProvider>> = vec![provider.clone()];
    let result = refresh(
        &providers,
        &deps,
        &ModelsRefreshOptions {
            allow_network: true,
            providers: None,
            force: false,
            cancelled: None,
        },
    )
    .await;
    assert!(result.errors.is_empty(), "{:?}", result.errors);

    let ids: Vec<String> = provider
        .all_models()
        .iter()
        .map(|model| model.id().to_string())
        .collect();
    assert_eq!(
        ids,
        vec!["m", "c"],
        "the gateway's chat and classifier models"
    );

    let sent = client.sent.lock().expect("not poisoned").clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].url, "https://radius.test/v1/config");
    assert_eq!(
        sent[0].headers.get("authorization").map(String::as_str),
        Some("Bearer secret")
    );
    let _ = JsonValue::Null;
}
