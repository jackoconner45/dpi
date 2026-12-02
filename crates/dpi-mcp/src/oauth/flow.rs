// The MCP OAuth client flow: discovery, PKCE authorization, code exchange, refresh, and step-up
// authorization, from `oauth/flow.ts` and `oauth/discovery.ts`.
//
// PKCE is the reason this exists: the client never sees a password, only a short-lived code that it
// proves it asked for by hashing a verifier it kept. The verifier is 43 characters of base64url (32
// random bytes), the challenge is `base64url(sha256(verifier))` without padding, and the token
// endpoint compares them.
//
// Two rules from the spec are enforced rather than trusted to the server:
//
//   * The issuer in a discovered metadata document must equal the URL it was fetched from, because a
//     malicious resource could otherwise point the client at an attacker's token endpoint.
//   * An authorization code must only be sent to the issuer that issued it (RFC 9207): the `iss`
//     parameter is compared with the metadata's issuer whenever either side provides one.

use std::collections::BTreeSet;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::{McpError, OAuthError};
use crate::http::{BodyStream, HeaderMap, McpFetch, McpHttpRequest, McpHttpResponse};
use crate::oauth::types::{
    AuthorizationServerMetadata, OAuthChallenge, OAuthClientInformationFull, OAuthClientMetadata,
    OAuthDiscoveryState, OAuthProtectedResourceMetadata, OAuthServerInfo, OAuthTokens, host_name,
    is_http_url, is_loopback_host, parse_authorization_server_metadata, parse_client_information,
    parse_oauth_tokens, parse_protected_resource_metadata,
};
use crate::protocol::types::LATEST_PROTOCOL_VERSION;

/// A Client ID Metadata Document: an https URL used as `client_id`, and a redirect URI it lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthClientMetadataDocument {
    pub url: String,
    pub redirect_url: String,
}

/// An authorization response: the code, the `state` it answers, and the issuer that sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthCallback {
    pub code: String,
    pub state: String,
    pub iss: Option<String>,
}

/// Where an application's OAuth state lives between steps.
#[async_trait::async_trait]
pub trait OAuthStateStore: Send + Sync {
    async fn load(&self) -> Result<Option<OAuthState>, McpError>;
    async fn save(&self, state: OAuthState) -> Result<(), McpError>;
}

/// Everything a sign-in or refresh keeps: the client it registered, the tokens, the pending
/// authorization's `state` and PKCE verifier, and what discovery found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OAuthState {
    pub server_url: String,
    pub client_information: Option<OAuthClientInformationFull>,
    pub tokens: Option<OAuthTokens>,
    /// When the access token expires, in milliseconds since the epoch, from `expires_in` at the time
    /// it was saved.
    pub tokens_expire_at: Option<f64>,
    pub code_verifier: Option<String>,
    pub oauth_state: Option<String>,
    pub discovery: Option<OAuthDiscoveryState>,
}

/// The client the flow works for: where its state lives and how it identifies itself.
#[async_trait::async_trait]
pub trait OAuthClientProvider: Send + Sync {
    /// The redirect URI the authorization request asks the server to send the code to.
    fn redirect_url(&self) -> &str;

    /// The metadata sent with a dynamic client registration.
    fn client_metadata(&self) -> OAuthClientMetadata;

    /// A Client ID Metadata Document to identify as instead of registering, or `None` to register.
    /// Called when no client information is stored; the document is not stored.
    fn client_metadata_document(
        &self,
        _metadata: Option<&AuthorizationServerMetadata>,
    ) -> Result<Option<OAuthClientMetadataDocument>, McpError> {
        Ok(None)
    }

    /// The `state` parameter of the authorization request, which the response must echo.
    async fn state(&self) -> Result<Option<String>, McpError>;

    async fn client_information(&self) -> Result<Option<OAuthClientInformationFull>, McpError>;

    async fn save_client_information(
        &self,
        _information: OAuthClientInformationFull,
    ) -> Result<(), McpError> {
        Ok(())
    }

    async fn tokens(&self) -> Result<Option<OAuthTokens>, McpError>;

    async fn save_tokens(&self, tokens: OAuthTokens) -> Result<(), McpError>;

    /// Hand the authorization URL to the application, which opens a browser or shows it.
    async fn redirect_to_authorization(&self, url: &Url) -> Result<(), McpError>;

    async fn save_code_verifier(&self, verifier: &str) -> Result<(), McpError>;

    async fn code_verifier(&self) -> Result<String, McpError>;

    /// Drop stored credentials after a flow failed in a way that means they are unusable.
    async fn invalidate_credentials(&self, _kind: CredentialKind) -> Result<(), McpError> {
        Ok(())
    }

    async fn save_discovery_state(&self, _state: OAuthDiscoveryState) -> Result<(), McpError> {
        Ok(())
    }

    async fn discovery_state(&self) -> Result<Option<OAuthDiscoveryState>, McpError> {
        Ok(None)
    }
}

/// Which credentials to drop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialKind {
    All,
    Client,
    Tokens,
    Verifier,
    Discovery,
}

/// Options of one authorization flow.
#[derive(Clone, Default)]
pub struct OAuthFlowOptions {
    pub server_url: Option<String>,
    pub authorization_code: Option<String>,
    /// `iss` parameter of the authorization response that delivered `authorization_code` (RFC 9207).
    pub iss: Option<String>,
    pub scope: Option<String>,
    pub resource_metadata_url: Option<Url>,
    /// Authorization server metadata to use instead of discovery. Trusted as configured.
    pub authorization_server_metadata_url: Option<Url>,
    pub skip_issuer_validation: bool,
    /// Go straight to the authorization redirect instead of refreshing stored tokens.
    pub skip_refresh: bool,
    /// Only refresh the stored tokens: return `Redirect` instead of registering a client or preparing
    /// an authorization request, so a pending authorization stays usable.
    pub refresh_only: bool,
    /// With `authorization_code`: the redirect URI the authorization request used.
    pub authorization_redirect_url: Option<String>,
    /// The fetcher to use. `None` means the flow has no network access, which fails loudly.
    pub fetch: Option<Arc<dyn McpFetch>>,
}

/// What a flow did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuthFlowResult {
    /// The tokens are (or were just) valid.
    Authorized,
    /// The user has to visit the authorization URL the provider was given.
    Redirect,
}

/// `discoverProtectedResourceMetadata`: the resource's metadata, or a 4xx/502 from the candidate URLs.
pub async fn discover_protected_resource_metadata(
    server_url: &Url,
    resource_metadata_url: Option<&Url>,
    protocol_version: Option<&str>,
    fetch: &dyn McpFetch,
) -> Result<OAuthProtectedResourceMetadata, McpError> {
    let version = protocol_version.unwrap_or(LATEST_PROTOCOL_VERSION);
    let mut response = fetch_metadata(
        match resource_metadata_url {
            Some(url) => url.clone(),
            None => well_known_url(server_url, "/.well-known/oauth-protected-resource", true),
        },
        fetch,
        version,
    )
    .await?;
    if resource_metadata_url.is_none()
        && server_url.path() != "/"
        && is_discovery_miss(response.status)
    {
        response.discard();
        response = fetch_metadata(
            well_known_url(server_url, "/.well-known/oauth-protected-resource", false),
            fetch,
            version,
        )
        .await?;
    }
    if !response.is_ok() {
        let status = response.status;
        response.discard();
        return Err(McpError::transport(format!(
            "HTTP {status} loading OAuth protected resource metadata"
        )));
    }
    let value = json_body(&mut response).await?;
    parse_protected_resource_metadata(&value).map_err(McpError::from)
}

/// The candidate metadata URLs of an authorization server, in the order they are tried.
pub fn build_authorization_server_discovery_urls(authorization_server_url: &Url) -> Vec<Url> {
    let path = path_suffix(authorization_server_url.path());
    let mut urls = vec![
        join_origin(
            authorization_server_url,
            &format!("/.well-known/oauth-authorization-server{path}"),
        ),
        join_origin(
            authorization_server_url,
            &format!("/.well-known/openid-configuration{path}"),
        ),
    ];
    if !path.is_empty() {
        urls.push(join_origin(
            authorization_server_url,
            &format!("{path}/.well-known/openid-configuration"),
        ));
    }
    urls
}

/// `discoverAuthorizationServerMetadata`: the first metadata document found, with its issuer checked
/// against the URL it came from.
pub async fn discover_authorization_server_metadata(
    authorization_server_url: &Url,
    fetch: &dyn McpFetch,
    protocol_version: Option<&str>,
    skip_issuer_validation: bool,
) -> Result<Option<AuthorizationServerMetadata>, McpError> {
    for url in build_authorization_server_discovery_urls(authorization_server_url) {
        let mut response = fetch_metadata(
            url.clone(),
            fetch,
            protocol_version.unwrap_or(LATEST_PROTOCOL_VERSION),
        )
        .await?;
        if !response.is_ok() {
            let status = response.status;
            response.discard();
            if is_discovery_miss(status) {
                continue;
            }
            return Err(McpError::transport(format!(
                "HTTP {status} loading authorization server metadata from {url}"
            )));
        }
        let value = json_body(&mut response).await?;
        let metadata = parse_authorization_server_metadata(&value).map_err(McpError::from)?;
        if !skip_issuer_validation {
            let expected = trim_trailing_slash(authorization_server_url.as_str());
            if trim_trailing_slash(&metadata.issuer) != expected {
                return Err(McpError::OAuth(OAuthError::IssuerMismatch {
                    expected: Some(expected.to_string()),
                    received: Some(metadata.issuer),
                }));
            }
        }
        return Ok(Some(metadata));
    }
    Ok(None)
}

/// `discoverOAuthServerInfo`.
pub async fn discover_oauth_server_info(
    server_url: &Url,
    resource_metadata_url: Option<&Url>,
    authorization_server_metadata_url: Option<&Url>,
    fetch: &dyn McpFetch,
    skip_issuer_validation: bool,
) -> Result<OAuthServerInfo, McpError> {
    let mut resource_metadata = None;
    match discover_protected_resource_metadata(server_url, resource_metadata_url, None, fetch).await
    {
        Ok(metadata) => resource_metadata = Some(metadata),
        Err(McpError::Io(_)) | Err(McpError::Transport(_)) => {
            return Err(McpError::Io(
                "network failure during OAuth discovery".into(),
            ));
        }
        Err(_) => {}
    }
    if let Some(url) = authorization_server_metadata_url {
        let mut response = fetch_metadata(url.clone(), fetch, LATEST_PROTOCOL_VERSION).await?;
        if !response.is_ok() {
            let status = response.status;
            response.discard();
            return Err(McpError::transport(format!(
                "HTTP {status} loading authorization server metadata from {url}"
            )));
        }
        let value = json_body(&mut response).await?;
        let metadata = parse_authorization_server_metadata(&value).map_err(McpError::from)?;
        return Ok(OAuthServerInfo {
            authorization_server_url: metadata.issuer.clone(),
            authorization_server_metadata: Some(metadata),
            resource_metadata,
        });
    }
    let authorization_server_url = resource_metadata
        .as_ref()
        .and_then(|metadata| metadata.authorization_servers.as_ref())
        .and_then(|servers| servers.first())
        .cloned()
        .unwrap_or_else(|| origin_root(server_url));
    let parsed = Url::parse(&authorization_server_url).map_err(|_| {
        McpError::transport(format!(
            "invalid authorization server URL {authorization_server_url}"
        ))
    })?;
    let metadata =
        discover_authorization_server_metadata(&parsed, fetch, None, skip_issuer_validation)
            .await?;
    Ok(OAuthServerInfo {
        authorization_server_url,
        authorization_server_metadata: metadata,
        resource_metadata,
    })
}

/// The resource a token is requested for, checked against the server URL.
pub fn select_resource(
    server_url: &Url,
    metadata: Option<&OAuthProtectedResourceMetadata>,
) -> Result<Option<String>, McpError> {
    let Some(metadata) = metadata else {
        return Ok(None);
    };
    let mut requested = server_url.clone();
    requested.set_fragment(None);
    let configured = Url::parse(&metadata.resource).map_err(|_| {
        McpError::transport(format!("invalid protected resource {}", metadata.resource))
    })?;
    let mismatch = || {
        McpError::transport(format!(
            "Protected resource {} does not match MCP server {requested}",
            metadata.resource
        ))
    };
    if requested.origin() != configured.origin() {
        return Err(mismatch());
    }
    let requested_path = if requested.path().ends_with('/') {
        requested.path().to_string()
    } else {
        format!("{}/", requested.path())
    };
    let configured_path = if configured.path().ends_with('/') {
        configured.path().to_string()
    } else {
        format!("{}/", configured.path())
    };
    if !requested_path.starts_with(&configured_path) {
        return Err(mismatch());
    }
    Ok(Some(metadata.resource.clone()))
}

/// `resourceUrlFromServerUrl`: the server URL without its fragment.
pub fn resource_url_from_server_url(server_url: &Url) -> Url {
    let mut url = server_url.clone();
    url.set_fragment(None);
    url
}

/// `parseWwwAuthenticate`: the bearer (or DPoP) challenge's parameters.
pub fn parse_www_authenticate(header: Option<&str>) -> OAuthChallenge {
    let Some(header) = header else {
        return OAuthChallenge::default();
    };
    let scheme = trim_start(header)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_lowercase();
    if scheme != "bearer" && scheme != "dpop" {
        return OAuthChallenge::default();
    }
    let resource_metadata = challenge_field(header, "resource_metadata");
    OAuthChallenge {
        resource_metadata_url: resource_metadata.and_then(|text| Url::parse(&text).ok()),
        scope: challenge_field(header, "scope"),
        error: challenge_field(header, "error"),
        error_description: challenge_field(header, "error_description"),
    }
}

/// `field(header, name)`: a quoted or token parameter, case-insensitively, with an empty value
/// counting as absent.
fn challenge_field(header: &str, name: &str) -> Option<String> {
    let lowered = header.to_ascii_lowercase();
    let needle = format!("{}= ", name).trim_end().to_string();
    let mut search_from = 0;
    while let Some(index) = lowered[search_from..].find(&needle) {
        let start = search_from + index;
        let before_ok = start == 0
            || lowered[..start]
                .chars()
                .next_back()
                .is_some_and(|character| character.is_whitespace() || character == ',');
        if !before_ok {
            search_from = start + 1;
            continue;
        }
        let value_start = start + needle.len();
        let original = &header[value_start..];
        if let Some(stripped) = original.strip_prefix('"') {
            let end = stripped.find('"').unwrap_or(0);
            let value = &stripped[..end];
            return if value.is_empty() {
                None
            } else {
                Some(value.to_string())
            };
        }
        let end = original
            .find(|character: char| character.is_whitespace() || character == ',')
            .unwrap_or(original.len());
        let value = &original[..end];
        return if value.is_empty() {
            None
        } else {
            Some(value.to_string())
        };
    }
    None
}

/// The PKCE verifier and its challenge.
pub async fn pkce() -> (String, String) {
    let bytes = random_bytes(32);
    let verifier = URL_SAFE_NO_PAD.encode(&bytes);
    let challenge = pkce_challenge(&verifier);
    (verifier, challenge)
}

/// `base64url(sha256(verifier))` without padding.
pub fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// 32 bytes from the operating system's entropy source.
pub fn random_bytes(count: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; count];
    // `getrandom` is not a dependency; the platform's `/dev/urandom` is, and a failure to read it is
    // a failure to sign in safely, so the caller's process aborts rather than reusing state.
    use std::io::Read;
    match std::fs::File::open("/dev/urandom") {
        Ok(mut file) => {
            file.read_exact(&mut bytes)
                .expect("the operating system's entropy source must be readable");
        }
        Err(error) => panic!("the operating system's entropy source must be readable: {error}"),
    }
    bytes
}

/// `startAuthorization`: the URL to open, and the verifier to keep for the exchange.
pub fn start_authorization(
    authorization_server_url: &Url,
    metadata: Option<&AuthorizationServerMetadata>,
    client_information: &OAuthClientInformationFull,
    redirect_url: &str,
    scope: Option<&str>,
    state: Option<&str>,
    resource: Option<&str>,
) -> Result<(Url, String), McpError> {
    if let Some(metadata) = metadata {
        if !metadata
            .response_types_supported
            .iter()
            .any(|kind| kind == "code")
        {
            return Err(McpError::transport(
                "Authorization server does not support authorization codes",
            ));
        }
        if let Some(methods) = &metadata.code_challenge_methods_supported {
            if !methods.iter().any(|method| method == "S256") {
                return Err(McpError::transport(
                    "Authorization server does not support PKCE S256",
                ));
            }
        }
    }
    let endpoint = match metadata {
        Some(metadata) => Url::parse(&metadata.authorization_endpoint)
            .map_err(|_| McpError::transport("invalid authorization endpoint"))?,
        None => authorization_server_url
            .join("/authorize")
            .map_err(|_| McpError::transport("invalid authorization endpoint"))?,
    };
    if !is_http_url(&endpoint) {
        return Err(McpError::transport(format!(
            "Invalid authorization endpoint {endpoint}"
        )));
    }
    let (verifier, challenge) = runtime_random_pkce();
    let mut url = endpoint;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", &client_information.client_id);
        query.append_pair("code_challenge", &challenge);
        query.append_pair("code_challenge_method", "S256");
        query.append_pair("redirect_uri", redirect_url);
        if let Some(state) = state {
            query.append_pair("state", state);
        }
        if let Some(scope) = scope {
            query.append_pair("scope", scope);
        }
        if scope.is_some_and(|scope| {
            scope
                .split_whitespace()
                .any(|item| item == "offline_access")
        }) {
            query.append_pair("prompt", "consent");
        }
        if let Some(resource) = resource {
            query.append_pair("resource", resource);
        }
    }
    Ok((url, verifier))
}

/// The same as [`pkce`], for the synchronous authorization-step builder.
fn runtime_random_pkce() -> (String, String) {
    let bytes = random_bytes(32);
    let verifier = URL_SAFE_NO_PAD.encode(&bytes);
    let challenge = pkce_challenge(&verifier);
    (verifier, challenge)
}

/// How the client authenticates at the token endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClientAuthMethod {
    ClientSecretBasic,
    ClientSecretPost,
    None,
}

fn select_client_auth_method(
    information: &OAuthClientInformationFull,
    supported: &[String],
) -> ClientAuthMethod {
    let hinted = information.token_endpoint_auth_method();
    if let Some(hinted) = hinted {
        let known = matches!(
            hinted,
            "client_secret_basic" | "client_secret_post" | "none"
        );
        if known && (supported.is_empty() || supported.iter().any(|method| method == hinted)) {
            return match hinted {
                "client_secret_basic" => ClientAuthMethod::ClientSecretBasic,
                "client_secret_post" => ClientAuthMethod::ClientSecretPost,
                _ => ClientAuthMethod::None,
            };
        }
    }
    let has_secret = information.client_secret.is_some();
    if supported.is_empty() {
        return if has_secret {
            ClientAuthMethod::ClientSecretBasic
        } else {
            ClientAuthMethod::None
        };
    }
    if has_secret
        && supported
            .iter()
            .any(|method| method == "client_secret_basic")
    {
        return ClientAuthMethod::ClientSecretBasic;
    }
    if has_secret
        && supported
            .iter()
            .any(|method| method == "client_secret_post")
    {
        return ClientAuthMethod::ClientSecretPost;
    }
    if supported.iter().any(|method| method == "none") {
        return ClientAuthMethod::None;
    }
    if has_secret {
        ClientAuthMethod::ClientSecretPost
    } else {
        ClientAuthMethod::None
    }
}

fn apply_client_authentication(
    method: ClientAuthMethod,
    information: &OAuthClientInformationFull,
    headers: &mut HeaderMap,
    params: &mut Vec<(String, String)>,
) -> Result<(), McpError> {
    if method == ClientAuthMethod::ClientSecretBasic {
        let Some(secret) = &information.client_secret else {
            return Err(McpError::transport(
                "client_secret_basic requires a client secret",
            ));
        };
        let credentials = format!("{}:{}", information.client_id, secret);
        headers.set(
            "Authorization",
            &format!("Basic {}", STANDARD.encode(credentials.as_bytes())),
        );
    } else {
        params.push(("client_id".into(), information.client_id.clone()));
        if method == ClientAuthMethod::ClientSecretPost {
            if let Some(secret) = &information.client_secret {
                params.push(("client_secret".into(), secret.clone()));
            }
        }
    }
    Ok(())
}

/// One token request.
pub struct TokenRequest<'a> {
    pub metadata: Option<&'a AuthorizationServerMetadata>,
    pub client_information: &'a OAuthClientInformationFull,
    pub resource: Option<&'a str>,
}

/// `exchangeAuthorizationCode`.
pub async fn exchange_authorization_code(
    authorization_server_url: &Url,
    request: &TokenRequest<'_>,
    code: &str,
    code_verifier: &str,
    redirect_url: &str,
    fetch: &dyn McpFetch,
) -> Result<OAuthTokens, McpError> {
    let params = vec![
        ("grant_type".into(), "authorization_code".into()),
        ("code".into(), code.to_string()),
        ("code_verifier".into(), code_verifier.to_string()),
        ("redirect_uri".into(), redirect_url.to_string()),
    ];
    token_request(authorization_server_url, request, params, fetch).await
}

/// `refreshAuthorization`: the token response, with the refresh token that was used filled in when
/// the server does not return one.
pub async fn refresh_authorization(
    authorization_server_url: &Url,
    request: &TokenRequest<'_>,
    refresh_token: &str,
    fetch: &dyn McpFetch,
) -> Result<OAuthTokens, McpError> {
    let params = vec![
        ("grant_type".into(), "refresh_token".into()),
        ("refresh_token".into(), refresh_token.to_string()),
    ];
    let mut tokens = token_request(authorization_server_url, request, params, fetch).await?;
    if tokens.refresh_token.is_none() {
        tokens.refresh_token = Some(refresh_token.to_string());
    }
    Ok(tokens)
}

async fn token_request(
    authorization_server_url: &Url,
    request: &TokenRequest<'_>,
    mut params: Vec<(String, String)>,
    fetch: &dyn McpFetch,
) -> Result<OAuthTokens, McpError> {
    let endpoint = match request.metadata {
        Some(metadata) => Url::parse(&metadata.token_endpoint)
            .map_err(|_| McpError::transport("invalid token endpoint"))?,
        None => authorization_server_url
            .join("/token")
            .map_err(|_| McpError::transport("invalid token endpoint"))?,
    };
    let endpoint = secure_endpoint(&endpoint)?;
    let mut headers = HeaderMap::new();
    headers.set("accept", "application/json");
    headers.set("content-type", "application/x-www-form-urlencoded");
    if let Some(resource) = request.resource {
        params.push(("resource".into(), resource.to_string()));
    }
    let method = select_client_auth_method(
        request.client_information,
        request
            .metadata
            .and_then(|metadata| metadata.token_endpoint_auth_methods_supported.as_deref())
            .unwrap_or(&[]),
    );
    apply_client_authentication(
        method,
        request.client_information,
        &mut headers,
        &mut params,
    )?;
    let mut response = fetch
        .fetch(McpHttpRequest {
            method: "POST",
            url: endpoint.clone(),
            headers,
            body: Some(form_encode(&params).into_bytes()),
            signal: None,
        })
        .await?;
    let text = body_text(&mut response).await;
    let value: Option<Value> = serde_json::from_str(&text).ok();
    // Servers may report OAuth errors with any status, so the body is checked before the status.
    if let Some(Value::Object(object)) = &value {
        if let Some(error) = object.get("error").and_then(Value::as_str) {
            return Err(McpError::OAuth(OAuthError::Response {
                code: error.to_string(),
                message: object
                    .get("error_description")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .unwrap_or(error)
                    .to_string(),
                error_uri: object
                    .get("error_uri")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            }));
        }
    }
    if !response.is_ok() {
        return Err(McpError::OAuth(OAuthError::Response {
            code: "server_error".into(),
            message: format!("HTTP {}: {text}", response.status),
            error_uri: None,
        }));
    }
    let value = value.ok_or_else(|| {
        McpError::OAuth(OAuthError::Response {
            code: "server_error".into(),
            message: "Invalid OAuth token response".into(),
            error_uri: None,
        })
    })?;
    parse_oauth_tokens(&value).map_err(McpError::from)
}

/// `registerClient`: dynamic client registration.
pub async fn register_client(
    authorization_server_url: &Url,
    metadata: Option<&AuthorizationServerMetadata>,
    client_metadata: &OAuthClientMetadata,
    scope: Option<&str>,
    fetch: &dyn McpFetch,
) -> Result<OAuthClientInformationFull, McpError> {
    let endpoint = metadata.and_then(|metadata| metadata.registration_endpoint.clone());
    if metadata.is_some() && endpoint.is_none() {
        return Err(McpError::transport(
            "Authorization server does not support dynamic client registration",
        ));
    }
    let url = match endpoint {
        Some(endpoint) => Url::parse(&endpoint)
            .map_err(|_| McpError::transport("invalid registration endpoint"))?,
        None => authorization_server_url
            .join("/register")
            .map_err(|_| McpError::transport("invalid registration endpoint"))?,
    };
    let mut body = client_metadata.clone();
    if body.scope.is_none() {
        body.scope = scope.map(str::to_string);
    }
    let text = serde_json::to_string(&body.to_value()).expect("client metadata serializes");
    let mut headers = HeaderMap::new();
    headers.set("accept", "application/json");
    headers.set("content-type", "application/json");
    let mut response = fetch
        .fetch(McpHttpRequest {
            method: "POST",
            url,
            headers,
            body: Some(text.into_bytes()),
            signal: None,
        })
        .await?;
    let body_text = body_text(&mut response).await;
    if !response.is_ok() {
        return Err(McpError::OAuth(OAuthError::Registration {
            status: response.status,
            body: body_text,
        }));
    }
    let value: Value = serde_json::from_str(&body_text)
        .map_err(|_| McpError::transport("Invalid OAuth client registration response"))?;
    parse_client_information(&value).map_err(McpError::from)
}

/// Scopes for a step-up authorization: the challenged scopes plus the ones granted so far, since a
/// challenge may list only the missing scopes and a token with just those would lose access the old
/// one had (SEP-2350). Without challenged scopes, `None` lets the flow pick its default.
pub fn step_up_scope(granted: Option<&str>, challenged: Option<&str>) -> Option<String> {
    let challenged = challenged?;
    let mut scopes: Vec<&str> = Vec::new();
    for scope in [granted, Some(challenged)].into_iter().flatten() {
        for item in scope.split_whitespace() {
            if !scopes.contains(&item) {
                scopes.push(item);
            }
        }
    }
    Some(scopes.join(" "))
}

/// `authorizeMcp`: run the flow, retrying after credentials were invalidated.
pub async fn authorize_mcp(
    provider: &dyn OAuthClientProvider,
    options: &OAuthFlowOptions,
) -> Result<OAuthFlowResult, McpError> {
    let mut stored_client_id: Option<String> = None;
    match run_flow(provider, options, &mut stored_client_id).await {
        Ok(result) => Ok(result),
        Err(McpError::OAuth(OAuthError::Response { code, .. }))
            if code == "invalid_client" || code == "unauthorized_client" =>
        {
            // A refresh keeps a pending authorization's `state` and verifier: they are the user's
            // sign-in. A client stored meanwhile is not the one the server rejected, so it stays.
            if options.refresh_only {
                let current = provider.client_information().await?;
                if current.map(|client| client.client_id) == stored_client_id {
                    for kind in [
                        CredentialKind::Client,
                        CredentialKind::Tokens,
                        CredentialKind::Discovery,
                    ] {
                        provider.invalidate_credentials(kind).await?;
                    }
                }
            } else {
                provider.invalidate_credentials(CredentialKind::All).await?;
            }
            run_flow(provider, options, &mut stored_client_id).await
        }
        Err(McpError::OAuth(OAuthError::Response { code, .. })) if code == "invalid_grant" => {
            provider
                .invalidate_credentials(CredentialKind::Tokens)
                .await?;
            run_flow(provider, options, &mut stored_client_id).await
        }
        Err(error) => Err(error),
    }
}

async fn run_flow(
    provider: &dyn OAuthClientProvider,
    options: &OAuthFlowOptions,
    stored_client_id: &mut Option<String>,
) -> Result<OAuthFlowResult, McpError> {
    let Some(fetch) = options.fetch.as_ref() else {
        return Err(McpError::transport(
            "OAuth flow has no HTTP fetcher configured",
        ));
    };
    let fetch = Arc::clone(fetch);
    let fetch: &dyn McpFetch = &*fetch;
    let server_url_text = match &options.server_url {
        Some(url) => url.clone(),
        None => provider.redirect_url().to_string(),
    };
    let server_url =
        Url::parse(&server_url_text).map_err(|_| McpError::transport("invalid MCP server URL"))?;
    let metadata_url = match &options.authorization_server_metadata_url {
        Some(url) => Some(secure_endpoint(url)?),
        None => None,
    };
    // With a configured metadata URL, discovery is not cached, so changing the URL applies at once.
    let cached = match &metadata_url {
        Some(_) => None,
        None => provider.discovery_state().await?,
    };
    let discovered = match cached {
        Some(cached) if !cached.authorization_server_url.is_empty() => {
            let authorization_server_url = Url::parse(&cached.authorization_server_url)
                .map_err(|_| McpError::transport("invalid cached authorization server URL"))?;
            let authorization_server_metadata = match cached.authorization_server_metadata {
                Some(metadata) => Some(metadata),
                None => {
                    discover_authorization_server_metadata(
                        &authorization_server_url,
                        fetch,
                        None,
                        options.skip_issuer_validation,
                    )
                    .await?
                }
            };
            OAuthServerInfo {
                authorization_server_url: cached.authorization_server_url,
                authorization_server_metadata,
                resource_metadata: cached.resource_metadata,
            }
        }
        _ => {
            discover_oauth_server_info(
                &server_url,
                options.resource_metadata_url.as_ref(),
                metadata_url.as_ref(),
                fetch,
                options.skip_issuer_validation,
            )
            .await?
        }
    };
    if metadata_url.is_none() {
        let mut state = OAuthDiscoveryState {
            authorization_server_url: discovered.authorization_server_url.clone(),
            authorization_server_metadata: discovered.authorization_server_metadata.clone(),
            resource_metadata: discovered.resource_metadata.clone(),
            resource_metadata_url: None,
        };
        if let Some(url) = &options.resource_metadata_url {
            state.resource_metadata_url = Some(url.to_string());
        }
        provider.save_discovery_state(state).await?;
    }
    let metadata = discovered.authorization_server_metadata.clone();
    let resource = select_resource(&server_url, discovered.resource_metadata.as_ref())?;
    // `||`, not a default: an empty scope (for example from `scopes_supported: []`) falls through.
    let scope = options
        .scope
        .clone()
        .filter(|scope| !scope.is_empty())
        .or_else(|| {
            discovered
                .resource_metadata
                .as_ref()
                .and_then(|metadata| metadata.scopes_supported.as_ref())
                .map(|scopes| scopes.join(" "))
                .filter(|scope| !scope.is_empty())
        })
        .or_else(|| provider.client_metadata().scope.clone());
    let stored = provider.client_information().await?;
    *stored_client_id = stored.as_ref().map(|client| client.client_id.clone());
    let client_document = match &stored {
        Some(_) => None,
        None => provider.client_metadata_document(metadata.as_ref())?,
    };
    if let Some(document) = &client_document {
        match Url::parse(&document.url) {
            Ok(url) if url.scheme() == "https" && url.path() != "/" => {}
            _ => return Err(McpError::transport("Invalid OAuth client metadata URL")),
        }
    }
    // The document's redirect URI may differ from the provider's, for example by a server-specific
    // path.
    let redirect_url = client_document
        .as_ref()
        .map(|document| document.redirect_url.clone())
        .unwrap_or_else(|| provider.redirect_url().to_string());
    // Checked first: another redirect URI also explains a client that is missing for the exchange.
    if let (Some(code), Some(authorization_redirect)) = (
        &options.authorization_code,
        &options.authorization_redirect_url,
    ) {
        let _ = code;
        if redirect_url != *authorization_redirect {
            return Err(McpError::transport(format!(
                "The code exchange would use the redirect URI {redirect_url}, but the authorization request used {authorization_redirect}"
            )));
        }
    }
    let mut client = stored;
    if client.is_none() {
        if let Some(document) = &client_document {
            client = Some(OAuthClientInformationFull {
                client_id: document.url.clone(),
                ..Default::default()
            });
        }
    }
    let client = match client {
        Some(client) => client,
        None => {
            if options.refresh_only {
                return Ok(OAuthFlowResult::Redirect);
            }
            if options.authorization_code.is_some() {
                return Err(McpError::transport(
                    "OAuth client information is missing during code exchange: the authorization request's client was removed, or the client settings changed",
                ));
            }
            let authorization_server_url = Url::parse(&discovered.authorization_server_url)
                .map_err(|_| McpError::transport("invalid authorization server URL"))?;
            let registered = register_client(
                &authorization_server_url,
                metadata.as_ref(),
                &provider.client_metadata(),
                scope.as_deref(),
                fetch,
            )
            .await?;
            provider.save_client_information(registered.clone()).await?;
            registered
        }
    };
    let request = TokenRequest {
        metadata: metadata.as_ref(),
        client_information: &client,
        resource: resource.as_deref(),
    };
    let authorization_server_url = Url::parse(&discovered.authorization_server_url)
        .map_err(|_| McpError::transport("invalid authorization server URL"))?;
    if let Some(code) = &options.authorization_code {
        // RFC 9207: never send a code from another authorization server to this one. Without
        // metadata there is no issuer to compare with, so any `iss` is rejected.
        if options.iss.is_some()
            || metadata
                .as_ref()
                .is_some_and(|metadata| metadata.authorization_response_iss_parameter_supported)
        {
            let expected = metadata.as_ref().map(|metadata| metadata.issuer.clone());
            if options.iss != expected {
                return Err(McpError::OAuth(OAuthError::IssuerMismatch {
                    expected,
                    received: options.iss.clone(),
                }));
            }
        }
        let verifier = provider.code_verifier().await?;
        let tokens = exchange_authorization_code(
            &authorization_server_url,
            &request,
            code,
            &verifier,
            &redirect_url,
            fetch,
        )
        .await?;
        // A response without `scope` grants the requested scope (RFC 6749 §5.1).
        provider
            .save_tokens(with_scope(tokens, scope.as_deref()))
            .await?;
        return Ok(OAuthFlowResult::Authorized);
    }
    let existing = match options.skip_refresh {
        true => None,
        false => provider.tokens().await?,
    };
    if let Some(existing) = &existing {
        if let Some(refresh_token) = &existing.refresh_token {
            match refresh_authorization(&authorization_server_url, &request, refresh_token, fetch)
                .await
            {
                Ok(tokens) => {
                    // A refresh without `scope` keeps the scope of the grant (RFC 6749 §6).
                    provider
                        .save_tokens(with_scope(tokens, existing.scope.as_deref()))
                        .await?;
                    return Ok(OAuthFlowResult::Authorized);
                }
                Err(error) => {
                    if options.skip_refresh {
                        return Err(error);
                    }
                    match &error {
                        McpError::OAuth(OAuthError::InsecureEndpoint { .. }) => return Err(error),
                        McpError::OAuth(OAuthError::Response { code, .. })
                            if code != "server_error" =>
                        {
                            return Err(error);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    if options.refresh_only {
        return Ok(OAuthFlowResult::Redirect);
    }
    let state = provider.state().await?;
    let (authorization_url, verifier) = start_authorization(
        &authorization_server_url,
        metadata.as_ref(),
        &client,
        &redirect_url,
        scope.as_deref(),
        state.as_deref(),
        resource.as_deref(),
    )?;
    provider.save_code_verifier(&verifier).await?;
    provider
        .redirect_to_authorization(&authorization_url)
        .await?;
    Ok(OAuthFlowResult::Redirect)
}

fn with_scope(tokens: OAuthTokens, scope: Option<&str>) -> OAuthTokens {
    match (&tokens.scope, scope) {
        (None, Some(scope)) if !scope.is_empty() => OAuthTokens {
            scope: Some(scope.to_string()),
            ..tokens
        },
        _ => tokens,
    }
}

/// Refuse to send credentials to a non-HTTPS endpoint, except on loopback.
fn secure_endpoint(url: &Url) -> Result<Url, McpError> {
    if url.scheme() != "https" && !is_loopback_host(&host_name(url)) {
        return Err(McpError::OAuth(OAuthError::InsecureEndpoint {
            endpoint: url.to_string(),
        }));
    }
    Ok(url.clone())
}

async fn fetch_metadata(
    url: Url,
    fetch: &dyn McpFetch,
    protocol_version: &str,
) -> Result<McpHttpResponse, McpError> {
    let mut headers = HeaderMap::new();
    headers.set("Accept", "application/json");
    headers.set("MCP-Protocol-Version", protocol_version);
    fetch
        .fetch(McpHttpRequest {
            method: "GET",
            url,
            headers,
            body: None,
            signal: None,
        })
        .await
}

/// 4xx and 502 mean "not here", so discovery tries the next candidate URL.
fn is_discovery_miss(status: u16) -> bool {
    (400..500).contains(&status) || status == 502
}

async fn json_body(response: &mut McpHttpResponse) -> Result<Value, McpError> {
    let text = body_text(response).await;
    serde_json::from_str(&text)
        .map_err(|error| McpError::transport(format!("Invalid JSON in OAuth metadata: {error}")))
}

async fn body_text(response: &mut McpHttpResponse) -> String {
    let Some(mut body) = response.body.take() else {
        return String::new();
    };
    let mut bytes = Vec::new();
    while let Some(chunk) = body.recv().await {
        match chunk {
            Ok(chunk) => bytes.extend_from_slice(&chunk),
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `/authorize` and `/token` are resolved against the origin, not the path.
fn join_origin(url: &Url, path: &str) -> Url {
    let mut base = url.clone();
    base.set_path("/");
    base.set_query(None);
    base.set_fragment(None);
    match base.join(path.trim_start_matches('/')) {
        Ok(joined) => joined,
        Err(_) => base,
    }
}

/// `/.well-known/<kind><path>` at the server's origin, with the server's path appended when `suffix`
/// is set.
fn well_known_url(server: &Url, kind: &str, suffix: bool) -> Url {
    let path = if suffix {
        path_suffix(server.path())
    } else {
        String::new()
    };
    join_origin(server, &format!("{kind}{path}"))
}

/// Path suffix for `/.well-known/<kind><path>`; empty for the root path.
fn path_suffix(path: &str) -> String {
    match path.strip_suffix('/') {
        Some(trimmed) => trimmed.to_string(),
        None if path == "/" => String::new(),
        None => path.to_string(),
    }
}

fn origin_root(url: &Url) -> String {
    let mut root = url.clone();
    root.set_path("/");
    root.set_query(None);
    root.set_fragment(None);
    root.to_string()
}

fn trim_trailing_slash(value: &str) -> &str {
    value.strip_suffix('/').unwrap_or(value)
}

fn trim_start(text: &str) -> &str {
    crate::js_string::trim_start(text)
}

/// `application/x-www-form-urlencoded`, which is what `URLSearchParams` writes.
fn form_encode(params: &[(String, String)]) -> String {
    let mut out = String::new();
    for (index, (name, value)) in params.iter().enumerate() {
        if index > 0 {
            out.push('&');
        }
        out.push_str(&percent_encode_form(name));
        out.push('=');
        out.push_str(&percent_encode_form(value));
    }
    out
}

fn percent_encode_form(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// A `BTreeSet` of scope names, for callers that need to compare grants.
pub fn scope_set(scope: Option<&str>) -> BTreeSet<String> {
    scope
        .map(|scope| scope.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

/// Reads a stream to its end, which a caller that has a body but no consumer needs.
pub async fn drain(mut body: BodyStream) {
    while body.recv().await.is_some() {}
}

/// Keeps `Map` in scope for the doc examples that build request bodies.
#[allow(dead_code)]
fn _object() -> Map<String, Value> {
    Map::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_is_unpadded_base64url_of_the_sha256() {
        // RFC 7636 appendix B's example vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let (verifier, challenge) = {
            let bytes = random_bytes(32);
            let verifier = URL_SAFE_NO_PAD.encode(&bytes);
            let challenge = pkce_challenge(&verifier);
            (verifier, challenge)
        };
        assert_eq!(verifier.len(), 43);
        assert_eq!(challenge.len(), 43);
        assert!(!verifier.contains('='));
    }

    #[test]
    fn a_challenge_is_read_from_a_bearer_header() {
        let challenge = parse_www_authenticate(Some(
            "Bearer resource_metadata=\"https://mcp.example/.well-known/oauth-protected-resource\", scope=\"a b\"",
        ));
        assert_eq!(
            challenge.resource_metadata_url.map(|url| url.to_string()),
            Some("https://mcp.example/.well-known/oauth-protected-resource".to_string())
        );
        assert_eq!(challenge.scope.as_deref(), Some("a b"));
        // A non-bearer scheme carries no OAuth parameters.
        assert_eq!(
            parse_www_authenticate(Some("Basic realm=\"x\"")),
            OAuthChallenge::default()
        );
        // An empty value counts as absent.
        assert_eq!(
            parse_www_authenticate(Some("Bearer scope=\"\"")),
            OAuthChallenge::default()
        );
    }

    #[test]
    fn step_up_keeps_the_granted_scopes_and_adds_the_challenged_ones() {
        assert_eq!(
            step_up_scope(Some("a b"), Some("b c")).as_deref(),
            Some("a b c")
        );
        assert_eq!(step_up_scope(None, None), None);
        assert_eq!(step_up_scope(Some("a"), None), None);
        assert_eq!(step_up_scope(None, Some("c")).as_deref(), Some("c"));
    }

    #[test]
    fn discovery_urls_try_the_path_form_then_the_root_form_then_oidc() {
        let server = Url::parse("https://auth.example/tenant1").expect("url");
        let urls: Vec<String> = build_authorization_server_discovery_urls(&server)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            urls,
            vec![
                "https://auth.example/.well-known/oauth-authorization-server/tenant1",
                "https://auth.example/.well-known/openid-configuration/tenant1",
                "https://auth.example/tenant1/.well-known/openid-configuration",
            ]
        );
        let root = Url::parse("https://auth.example").expect("url");
        assert_eq!(build_authorization_server_discovery_urls(&root).len(), 2);
    }

    #[test]
    fn resource_selection_requires_the_same_origin_and_a_path_prefix() {
        let server = Url::parse("https://mcp.example/mcp").expect("url");
        let metadata = |resource: &str| OAuthProtectedResourceMetadata {
            resource: resource.to_string(),
            ..Default::default()
        };
        assert_eq!(
            select_resource(&server, Some(&metadata("https://mcp.example/mcp"))).expect("ok"),
            Some("https://mcp.example/mcp".to_string())
        );
        assert!(select_resource(&server, Some(&metadata("https://other.example/mcp"))).is_err());
        assert!(select_resource(&server, Some(&metadata("https://mcp.example/other"))).is_err());
    }

    #[test]
    fn form_encoding_matches_url_search_params() {
        assert_eq!(form_encode(&[("a b".into(), "c/d".into())]), "a+b=c%2Fd");
    }

    #[test]
    fn an_authorization_request_carries_the_pkce_challenge() {
        let server = Url::parse("https://auth.example").expect("url");
        let client = OAuthClientInformationFull {
            client_id: "client-1".into(),
            ..Default::default()
        };
        let (url, verifier) = start_authorization(
            &server,
            None,
            &client,
            "http://127.0.0.1:1234/callback",
            Some("offline_access read"),
            Some("state-1"),
            None,
        )
        .expect("authorization");
        let pairs: std::collections::HashMap<String, String> =
            url.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(pairs.get("client_id").map(String::as_str), Some("client-1"));
        assert_eq!(
            pairs.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(
            pairs.get("code_challenge").map(String::as_str),
            Some(pkce_challenge(&verifier).as_str())
        );
        assert_eq!(pairs.get("state").map(String::as_str), Some("state-1"));
        assert_eq!(pairs.get("prompt").map(String::as_str), Some("consent"));
    }
}
