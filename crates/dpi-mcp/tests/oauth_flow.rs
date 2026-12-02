// The OAuth client flow against a scripted authorization server.
//
// What matters here is the sequence and the bytes: discovery URLs in the order they are tried, the
// issuer check that stops a resource from pointing the client at another server's token endpoint,
// the PKCE verifier's hash, and the token request's form body. All of it runs through `McpFetch`, so
// the server is a script rather than a socket.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use dpi_mcp::error::{McpError, OAuthError};
use dpi_mcp::http::{HeaderMap, McpFetch, McpHttpRequest, McpHttpResponse};
use dpi_mcp::oauth::flow::OAuthClientProvider;
use dpi_mcp::oauth::flow::{
    OAuthFlowOptions, OAuthFlowResult, TokenRequest, authorize_mcp,
    build_authorization_server_discovery_urls, discover_authorization_server_metadata,
    discover_protected_resource_metadata, exchange_authorization_code, parse_www_authenticate,
    pkce, pkce_challenge, refresh_authorization, register_client, select_resource,
    start_authorization, step_up_scope,
};
use dpi_mcp::oauth::provider::{McpOAuthProvider, McpOAuthProviderOptions, MemoryOAuthStateStore};
use dpi_mcp::oauth::types::{
    OAuthClientInformationFull, OAuthClientMetadata, parse_authorization_server_metadata,
    parse_oauth_tokens, parse_protected_resource_metadata,
};
use serde_json::{Value, json};
use url::Url;

/// One recorded request.
#[derive(Clone, Debug)]
struct Recorded {
    url: String,
    headers: HeaderMap,
    body: Option<String>,
}

/// A response a scripted server returns: status, headers, and body bytes.
type ScriptedResponse = (u16, Vec<(&'static str, &'static str)>, Vec<u8>);

/// Decides a response from the request.
type Route = Box<dyn Fn(&Recorded) -> ScriptedResponse + Send + Sync>;

/// A scripted `fetch`: `route` decides the answer from the request.
struct ScriptedFetch {
    route: Route,
    requests: Mutex<Vec<Recorded>>,
}

#[async_trait::async_trait]
impl McpFetch for ScriptedFetch {
    async fn fetch(&self, request: McpHttpRequest) -> Result<McpHttpResponse, McpError> {
        let recorded = Recorded {
            url: request.url.to_string(),
            headers: request.headers.clone(),
            body: request
                .body
                .as_ref()
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
        };
        self.requests
            .lock()
            .expect("requests")
            .push(recorded.clone());
        let (status, headers, body) = (self.route)(&recorded);
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        if !body.is_empty() {
            sender.send(Ok(body)).await.expect("queued");
        }
        drop(sender);
        Ok(McpHttpResponse {
            status,
            headers: HeaderMap::from_pairs(headers),
            body: Some(receiver),
        })
    }
}

impl ScriptedFetch {
    fn new(route: impl Fn(&Recorded) -> ScriptedResponse + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            route: Box::new(route),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn urls(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("requests")
            .iter()
            .map(|request| request.url.clone())
            .collect()
    }
}

fn json_response(value: Value) -> ScriptedResponse {
    (
        200,
        vec![("content-type", "application/json")],
        serde_json::to_vec(&value).expect("serializes"),
    )
}

fn server_metadata(issuer: &str) -> Value {
    json!({
        "issuer": issuer,
        "authorization_endpoint": "https://auth.example/authorize",
        "token_endpoint": "https://auth.example/token",
        "registration_endpoint": "https://auth.example/register",
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
    })
}

#[test]
fn pkce_matches_the_rfc_vector() {
    // RFC 7636 appendix B.
    assert_eq!(
        pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let (verifier, challenge) = runtime.block_on(pkce());
    assert_eq!(verifier.len(), 43);
    assert_eq!(pkce_challenge(&verifier), challenge);
    assert!(!verifier.contains('='));
}

#[test]
fn both_token_endpoint_auth_methods_put_the_secret_where_the_method_says() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let client = OAuthClientInformationFull {
        client_id: "id".into(),
        client_secret: Some("secret".into()),
        ..Default::default()
    };
    let metadata = parse_authorization_server_metadata(&json!({
        "issuer": "https://auth.example",
        "authorization_endpoint": "https://auth.example/authorize",
        "token_endpoint": "https://auth.example/token",
        "response_types_supported": ["code"],
        "token_endpoint_auth_methods_supported": ["client_secret_basic"],
    }))
    .expect("metadata");
    let fetch = ScriptedFetch::new(|_request| {
        json_response(json!({ "access_token": "a", "token_type": "bearer" }))
    });
    runtime
        .block_on(exchange_authorization_code(
            &Url::parse("https://auth.example").expect("url"),
            &TokenRequest {
                metadata: Some(&metadata),
                client_information: &client,
                resource: None,
            },
            "code",
            "verifier",
            "http://127.0.0.1:1234/callback",
            fetch.as_ref(),
        ))
        .expect("exchange");
    let requests = fetch.requests.lock().expect("requests");
    let request = &requests[0];
    // `client_secret_basic`: base64 of `id:secret`, and no secret in the body.
    assert_eq!(
        request.headers.get("authorization"),
        Some(format!("Basic {}", base64_standard("id:secret")).as_str())
    );
    let body = request.body.as_deref().expect("body");
    assert!(body.contains("grant_type=authorization_code"));
    assert!(body.contains("code_verifier=verifier"));
    assert!(!body.contains("client_secret"));
    drop(requests);

    let metadata_post = parse_authorization_server_metadata(&json!({
        "issuer": "https://auth.example",
        "authorization_endpoint": "https://auth.example/authorize",
        "token_endpoint": "https://auth.example/token",
        "response_types_supported": ["code"],
        "token_endpoint_auth_methods_supported": ["client_secret_post"],
    }))
    .expect("metadata");
    let fetch = ScriptedFetch::new(|_request| {
        json_response(json!({ "access_token": "a", "token_type": "bearer" }))
    });
    runtime
        .block_on(exchange_authorization_code(
            &Url::parse("https://auth.example").expect("url"),
            &TokenRequest {
                metadata: Some(&metadata_post),
                client_information: &client,
                resource: None,
            },
            "code",
            "verifier",
            "http://127.0.0.1:1234/callback",
            fetch.as_ref(),
        ))
        .expect("exchange");
    let requests = fetch.requests.lock().expect("requests");
    let body = requests[0].body.as_deref().expect("body");
    assert!(body.contains("client_secret=secret"));
    assert!(requests[0].headers.get("authorization").is_none());
}

fn base64_standard(text: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(text)
}

#[test]
fn discovery_urls_put_the_path_form_first_and_the_oidc_form_last() {
    let urls: Vec<String> = build_authorization_server_discovery_urls(
        &Url::parse("https://auth.example/tenant").expect("url"),
    )
    .iter()
    .map(ToString::to_string)
    .collect();
    assert_eq!(
        urls,
        vec![
            "https://auth.example/.well-known/oauth-authorization-server/tenant",
            "https://auth.example/.well-known/openid-configuration/tenant",
            "https://auth.example/tenant/.well-known/openid-configuration",
        ]
    );
    // A trailing slash is the same path as none.
    let with_slash = build_authorization_server_discovery_urls(
        &Url::parse("https://auth.example/tenant/").expect("url"),
    );
    assert_eq!(with_slash.len(), 3);
    assert_eq!(with_slash[0].to_string(), urls[0]);
}

#[tokio::test]
async fn a_mismatched_issuer_is_rejected() {
    let fetch =
        ScriptedFetch::new(|_request| json_response(server_metadata("https://attacker.example")));
    let error = discover_authorization_server_metadata(
        &Url::parse("https://auth.example").expect("url"),
        fetch.as_ref(),
        None,
        false,
    )
    .await
    .expect_err("issuer mismatch");
    match error {
        McpError::OAuth(OAuthError::IssuerMismatch { expected, received }) => {
            assert_eq!(expected.as_deref(), Some("https://auth.example"));
            assert_eq!(received.as_deref(), Some("https://attacker.example"));
        }
        other => panic!("expected an issuer mismatch, got {other:?}"),
    }
    // Skipping the check is what a configured metadata URL does.
    let fetch =
        ScriptedFetch::new(|_request| json_response(server_metadata("https://attacker.example")));
    let metadata = discover_authorization_server_metadata(
        &Url::parse("https://auth.example").expect("url"),
        fetch.as_ref(),
        None,
        true,
    )
    .await
    .expect("trusted");
    assert_eq!(
        metadata.expect("metadata").issuer,
        "https://attacker.example"
    );
}

#[tokio::test]
async fn a_discovery_miss_falls_through_to_the_next_candidate_url() {
    let fetch = ScriptedFetch::new(|request| {
        if request
            .url
            .contains("/.well-known/oauth-authorization-server/tenant")
        {
            (404, vec![], Vec::new())
        } else if request.url.contains("openid-configuration") {
            (500, vec![], Vec::new())
        } else {
            json_response(server_metadata("https://auth.example"))
        }
    });
    // The 404 is a miss and the next URL is tried; a 500 is not a miss and fails the discovery.
    let error = discover_authorization_server_metadata(
        &Url::parse("https://auth.example/tenant").expect("url"),
        fetch.as_ref(),
        None,
        false,
    )
    .await
    .expect_err("server error");
    assert!(error.to_string().contains("HTTP 500"));
    assert_eq!(fetch.urls().len(), 2);
}

#[tokio::test]
async fn protected_resource_metadata_falls_back_to_the_root_well_known_path() {
    let fetch = ScriptedFetch::new(|request| {
        if request.url == "https://mcp.example/.well-known/oauth-protected-resource/mcp" {
            (404, vec![], Vec::new())
        } else {
            json_response(json!({
                "resource": "https://mcp.example/mcp",
                "authorization_servers": ["https://auth.example"],
                "scopes_supported": ["read"],
            }))
        }
    });
    let metadata = discover_protected_resource_metadata(
        &Url::parse("https://mcp.example/mcp").expect("url"),
        None,
        None,
        fetch.as_ref(),
    )
    .await
    .expect("metadata");
    assert_eq!(metadata.resource, "https://mcp.example/mcp");
    assert_eq!(
        metadata.authorization_servers,
        Some(vec!["https://auth.example".to_string()])
    );
    assert_eq!(fetch.urls().len(), 2);
}

#[test]
fn a_resource_must_share_the_servers_origin_and_cover_its_path() {
    let server = Url::parse("https://mcp.example/mcp").expect("url");
    let metadata = parse_protected_resource_metadata(&json!({
        "resource": "https://mcp.example",
    }))
    .expect("metadata");
    assert_eq!(
        select_resource(&server, Some(&metadata)).expect("matches"),
        Some("https://mcp.example".to_string())
    );
    let other_path = parse_protected_resource_metadata(&json!({
        "resource": "https://mcp.example/other",
    }))
    .expect("metadata");
    assert!(select_resource(&server, Some(&other_path)).is_err());
    let other_host = parse_protected_resource_metadata(&json!({
        "resource": "https://elsewhere.example/mcp",
    }))
    .expect("metadata");
    assert!(select_resource(&server, Some(&other_host)).is_err());
    assert_eq!(select_resource(&server, None).expect("none"), None);
}

#[test]
fn an_authorization_request_carries_pkce_state_scope_and_the_resource() {
    let client = OAuthClientInformationFull {
        client_id: "client-1".into(),
        ..Default::default()
    };
    let (url, verifier) = start_authorization(
        &Url::parse("https://auth.example").expect("url"),
        None,
        &client,
        "http://127.0.0.1:4321/callback",
        Some("read offline_access"),
        Some("state-9"),
        Some("https://mcp.example/mcp"),
    )
    .expect("authorization");
    let pairs: BTreeMap<String, String> = url.query_pairs().into_owned().collect();
    assert_eq!(pairs["response_type"], "code");
    assert_eq!(pairs["client_id"], "client-1");
    assert_eq!(pairs["code_challenge_method"], "S256");
    assert_eq!(pairs["code_challenge"], pkce_challenge(&verifier));
    assert_eq!(pairs["redirect_uri"], "http://127.0.0.1:4321/callback");
    assert_eq!(pairs["state"], "state-9");
    assert_eq!(pairs["scope"], "read offline_access");
    // `offline_access` asks the server to show its consent page.
    assert_eq!(pairs["prompt"], "consent");
    assert_eq!(pairs["resource"], "https://mcp.example/mcp");
}

#[test]
fn a_retry_keeps_the_refresh_token_when_the_server_omits_one() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let client = OAuthClientInformationFull {
        client_id: "id".into(),
        ..Default::default()
    };
    let fetch = ScriptedFetch::new(|_request| {
        json_response(json!({ "access_token": "new", "token_type": "bearer" }))
    });
    let tokens = runtime
        .block_on(refresh_authorization(
            &Url::parse("https://auth.example").expect("url"),
            &TokenRequest {
                metadata: None,
                client_information: &client,
                resource: None,
            },
            "refresh-1",
            fetch.as_ref(),
        ))
        .expect("refresh");
    assert_eq!(tokens.refresh_token.as_deref(), Some("refresh-1"));
    assert_eq!(tokens.access_token, "new");
}

#[test]
fn a_token_error_body_wins_over_the_status() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let client = OAuthClientInformationFull {
        client_id: "id".into(),
        ..Default::default()
    };
    let fetch = ScriptedFetch::new(|_request| {
        (
            400,
            vec![("content-type", "application/json")],
            serde_json::to_vec(&json!({
                "error": "invalid_grant",
                "error_description": "the code expired",
                "error_uri": "https://auth.example/errors#expired",
            }))
            .expect("serializes"),
        )
    });
    let error = runtime
        .block_on(exchange_authorization_code(
            &Url::parse("https://auth.example").expect("url"),
            &TokenRequest {
                metadata: None,
                client_information: &client,
                resource: None,
            },
            "code",
            "verifier",
            "http://127.0.0.1/cb",
            fetch.as_ref(),
        ))
        .expect_err("invalid_grant");
    match error {
        McpError::OAuth(OAuthError::Response {
            code,
            message,
            error_uri,
        }) => {
            assert_eq!(code, "invalid_grant");
            assert_eq!(message, "the code expired");
            assert_eq!(
                error_uri.as_deref(),
                Some("https://auth.example/errors#expired")
            );
        }
        other => panic!("expected an OAuth error, got {other:?}"),
    }
}

#[test]
fn registration_sends_the_client_metadata_with_its_application_type() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let fetch = ScriptedFetch::new(|_request| {
        json_response(json!({
            "client_id": "registered",
            "client_secret": "s3cret",
            "token_endpoint_auth_method": "client_secret_post",
        }))
    });
    let metadata = OAuthClientMetadata {
        redirect_uris: vec!["http://127.0.0.1:1234/callback".into()],
        ..Default::default()
    };
    let registered = runtime
        .block_on(register_client(
            &Url::parse("https://auth.example").expect("url"),
            None,
            &metadata,
            Some("read"),
            fetch.as_ref(),
        ))
        .expect("registered");
    assert_eq!(registered.client_id, "registered");
    assert_eq!(
        registered.token_endpoint_auth_method(),
        Some("client_secret_post")
    );
    let requests = fetch.requests.lock().expect("requests");
    assert_eq!(requests[0].url, "https://auth.example/register");
    let body: Value =
        serde_json::from_str(requests[0].body.as_deref().expect("body")).expect("json");
    assert_eq!(body["application_type"], json!("native"));
    assert_eq!(body["scope"], json!("read"));
    assert_eq!(
        body["redirect_uris"],
        json!(["http://127.0.0.1:1234/callback"])
    );
}

#[test]
fn credentials_are_never_sent_to_a_plain_http_endpoint() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let client = OAuthClientInformationFull {
        client_id: "id".into(),
        ..Default::default()
    };
    let fetch = ScriptedFetch::new(|_request| {
        json_response(json!({"access_token": "a", "token_type": "bearer"}))
    });
    let metadata = parse_authorization_server_metadata(&json!({
        "issuer": "http://auth.example",
        "authorization_endpoint": "http://auth.example/authorize",
        "token_endpoint": "http://auth.example/token",
        "response_types_supported": ["code"],
    }))
    .expect("metadata");
    let error = runtime
        .block_on(exchange_authorization_code(
            &Url::parse("http://auth.example").expect("url"),
            &TokenRequest {
                metadata: Some(&metadata),
                client_information: &client,
                resource: None,
            },
            "code",
            "verifier",
            "http://127.0.0.1/cb",
            fetch.as_ref(),
        ))
        .expect_err("insecure");
    assert!(matches!(
        error,
        McpError::OAuth(OAuthError::InsecureEndpoint { .. })
    ));
    assert!(fetch.requests.lock().expect("requests").is_empty());
}

#[test]
fn a_bearer_challenge_is_parsed_case_insensitively() {
    let challenge = parse_www_authenticate(Some(
        "bearer resource_metadata=https://mcp.example/meta, scope=\"a b\", error=insufficient_scope",
    ));
    assert_eq!(
        challenge.resource_metadata_url.map(|url| url.to_string()),
        Some("https://mcp.example/meta".to_string())
    );
    assert_eq!(challenge.scope.as_deref(), Some("a b"));
    assert_eq!(challenge.error.as_deref(), Some("insufficient_scope"));
    assert_eq!(parse_www_authenticate(None).scope, None);
}

#[test]
fn a_step_up_asks_for_the_granted_and_challenged_scopes() {
    assert_eq!(
        step_up_scope(Some("a"), Some("b a")).as_deref(),
        Some("a b")
    );
    assert_eq!(step_up_scope(None, Some("b")).as_deref(), Some("b"));
    assert_eq!(step_up_scope(Some("a"), None), None);
}

/// A provider over a memory store, with a redirect handler that records the URL.
fn provider(
    store: Arc<dyn dpi_mcp::oauth::provider::McpOAuthStateStore>,
    redirects: Arc<Mutex<Vec<String>>>,
) -> McpOAuthProvider {
    McpOAuthProvider::new(McpOAuthProviderOptions {
        server_url: Url::parse("https://mcp.example/mcp").expect("url"),
        redirect_url: "http://127.0.0.1:1234/callback".into(),
        client_metadata: OAuthClientMetadata {
            redirect_uris: vec!["http://127.0.0.1:1234/callback".into()],
            ..Default::default()
        },
        client_metadata_document: None,
        client_id: None,
        client_secret: None,
        store: Some(store),
        on_redirect: Arc::new(move |url: &Url| {
            redirects.lock().expect("redirects").push(url.to_string());
            Ok(())
        }),
    })
}

#[tokio::test]
async fn the_flow_registers_a_client_and_returns_the_authorization_redirect() {
    let redirects = Arc::new(Mutex::new(Vec::new()));
    let store: Arc<dyn dpi_mcp::oauth::provider::McpOAuthStateStore> =
        Arc::new(MemoryOAuthStateStore::new());
    let provider = provider(Arc::clone(&store), Arc::clone(&redirects));
    let fetch = ScriptedFetch::new(|request| {
        if request.url.contains("oauth-protected-resource") {
            json_response(json!({
                "resource": "https://mcp.example/mcp",
                "authorization_servers": ["https://auth.example"],
                "scopes_supported": ["read"],
            }))
        } else if request.url.contains("oauth-authorization-server") {
            json_response(server_metadata("https://auth.example"))
        } else if request.url.ends_with("/register") {
            json_response(
                json!({ "client_id": "registered", "redirect_uris": ["http://127.0.0.1:1234/callback"] }),
            )
        } else {
            (404, vec![], Vec::new())
        }
    });
    let options = OAuthFlowOptions {
        server_url: Some("https://mcp.example/mcp".into()),
        fetch: Some(Arc::clone(&fetch) as Arc<dyn McpFetch>),
        ..OAuthFlowOptions::default()
    };
    let result = authorize_mcp(&provider, &options).await.expect("flow");
    assert_eq!(result, OAuthFlowResult::Redirect);
    assert_eq!(redirects.lock().expect("redirects").len(), 1);
    let url = Url::parse(&redirects.lock().expect("redirects")[0]).expect("url");
    let pairs: BTreeMap<String, String> = url.query_pairs().into_owned().collect();
    assert_eq!(pairs["client_id"], "registered");
    assert_eq!(pairs["scope"], "read");
    // The client and the discovery state were stored, and the PKCE verifier with them.
    assert!(
        provider
            .client_information()
            .await
            .expect("client")
            .is_some()
    );
    assert!(provider.code_verifier().await.is_ok());
    assert!(
        provider
            .discovery_state()
            .await
            .expect("discovery")
            .is_some()
    );
}

#[tokio::test]
async fn a_stored_refresh_token_is_refreshed_without_a_redirect() {
    let redirects = Arc::new(Mutex::new(Vec::new()));
    let store = Arc::new(MemoryOAuthStateStore::new());
    let store_dyn: Arc<dyn dpi_mcp::oauth::provider::McpOAuthStateStore> = store.clone();
    let provider = provider(store_dyn, Arc::clone(&redirects));
    let fetch = ScriptedFetch::new(|request| {
        if request.url.contains("oauth-protected-resource") {
            json_response(json!({
                "resource": "https://mcp.example/mcp",
                "authorization_servers": ["https://auth.example"],
            }))
        } else if request.url.contains("oauth-authorization-server") {
            json_response(server_metadata("https://auth.example"))
        } else if request.url.ends_with("/token") {
            json_response(
                json!({ "access_token": "fresh", "token_type": "bearer", "expires_in": 3600 }),
            )
        } else {
            (404, vec![], Vec::new())
        }
    });
    // Stored state for this server: a registered client and a refresh token.
    dpi_mcp::oauth::provider::McpOAuthStateStore::save(
        store.as_ref(),
        dpi_mcp::oauth::flow::OAuthState {
            server_url: "https://mcp.example/mcp".into(),
            client_information: Some(OAuthClientInformationFull {
                client_id: "registered".into(),
                ..Default::default()
            }),
            tokens: Some(parse_oauth_tokens(&json!({
                "access_token": "stale", "token_type": "bearer", "refresh_token": "refresh-1", "scope": "read",
            }))
            .expect("tokens")),
            ..Default::default()
        },
    )
    .await
    .expect("saved");

    let options = OAuthFlowOptions {
        server_url: Some("https://mcp.example/mcp".into()),
        fetch: Some(Arc::clone(&fetch) as Arc<dyn McpFetch>),
        ..OAuthFlowOptions::default()
    };
    let result = authorize_mcp(&provider, &options).await.expect("flow");
    assert_eq!(result, OAuthFlowResult::Authorized);
    assert!(redirects.lock().expect("redirects").is_empty());
    let tokens = provider.tokens().await.expect("tokens").expect("some");
    assert_eq!(tokens.access_token, "fresh");
    assert_eq!(tokens.refresh_token.as_deref(), Some("refresh-1"));
    assert!(provider.tokens_expire_at().await.expect("expiry").is_some());
}

#[tokio::test]
async fn a_refresh_only_flow_does_not_register_or_redirect() {
    let redirects = Arc::new(Mutex::new(Vec::new()));
    let store: Arc<dyn dpi_mcp::oauth::provider::McpOAuthStateStore> =
        Arc::new(MemoryOAuthStateStore::new());
    let provider = provider(Arc::clone(&store), Arc::clone(&redirects));
    let fetch = ScriptedFetch::new(|request| {
        if request.url.contains("oauth-protected-resource") {
            json_response(json!({
                "resource": "https://mcp.example/mcp",
                "authorization_servers": ["https://auth.example"],
            }))
        } else if request.url.contains("oauth-authorization-server") {
            json_response(server_metadata("https://auth.example"))
        } else {
            (404, vec![], Vec::new())
        }
    });
    let options = OAuthFlowOptions {
        server_url: Some("https://mcp.example/mcp".into()),
        fetch: Some(Arc::clone(&fetch) as Arc<dyn McpFetch>),
        refresh_only: true,
        ..OAuthFlowOptions::default()
    };
    assert_eq!(
        authorize_mcp(&provider, &options).await.expect("flow"),
        OAuthFlowResult::Redirect
    );
    assert!(redirects.lock().expect("redirects").is_empty());
    // No registration request was made.
    assert!(
        !fetch.urls().iter().any(|url| url.ends_with("/register")),
        "urls were {:?}",
        fetch.urls()
    );
}

#[tokio::test]
async fn stored_state_for_another_server_is_ignored() {
    let store = Arc::new(MemoryOAuthStateStore::new());
    dpi_mcp::oauth::provider::McpOAuthStateStore::save(
        store.as_ref(),
        dpi_mcp::oauth::flow::OAuthState {
            server_url: "https://other.example/mcp".into(),
            tokens: Some(
                parse_oauth_tokens(&json!({
                    "access_token": "leaked", "token_type": "bearer",
                }))
                .expect("tokens"),
            ),
            ..Default::default()
        },
    )
    .await
    .expect("saved");
    let redirects = Arc::new(Mutex::new(Vec::new()));
    let provider = provider(store, redirects);
    // The provider's server URL is different, so it sees no tokens and no state.
    assert!(provider.tokens().await.expect("tokens").is_none());
    assert!(
        provider
            .client_information()
            .await
            .expect("client")
            .is_none()
    );
}

#[test]
fn tokens_without_an_expiry_report_none() {
    let tokens = parse_oauth_tokens(&json!({ "access_token": "a", "token_type": "bearer" }))
        .expect("tokens");
    assert_eq!(tokens.expires_in, None);
    let with_expiry = parse_oauth_tokens(&json!({
        "access_token": "a", "token_type": "bearer", "expires_in": 60,
    }))
    .expect("tokens");
    assert_eq!(with_expiry.expires_in, Some(60.0));
}
