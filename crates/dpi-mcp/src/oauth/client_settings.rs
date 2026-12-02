// The OAuth client one MCP server signs in with, from `oauth/client-settings.ts`.
//
// A server's settings say how its client identifies itself: a pre-registered client, a Client ID
// Metadata Document, or dynamic client registration. Everything that decides between those lives
// here, so the sign-in (`sign_in.rs`) and the refresher (`auth_provider.rs`) cannot disagree about
// which redirect URI applies.
//
// Two rules are load-bearing:
//
//   * `application_type` is derived from the redirect URIs by `types.rs`, and a loopback redirect
//     makes the client `native`; an OpenID Connect server otherwise assumes `web` and rejects the
//     registration.
//   * A Client ID Metadata Document is only offered when the server supports documents for public
//     clients. Without the `iss` parameter in authorization responses (RFC 9207), the document and
//     its redirect URI are specific to the MCP server, so a response cannot be mixed up with one
//     from another authorization server (RFC 9700 section 4.4.2.2).
//
// ## Divergence: the fetcher is injected, not global
//
// JavaScript reads `globalThis.fetch` when `timedFetch()` is called without one. Rust has no global
// fetcher, so every entry point that performs requests takes an `Arc<dyn McpFetch>`; `timed_fetch`
// adds the same 15-second bound the original sets with `AbortSignal.timeout`.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::{McpError, OAuthError};
use crate::http::{McpFetch, McpHttpRequest, McpHttpResponse};
use crate::oauth::flow::OAuthClientMetadataDocument;
use crate::oauth::provider::{McpOAuthProvider, McpOAuthProviderOptions, RedirectHandler};
// The store traits are part of this module's public surface: `McpOAuthServerStore` extends it, so a
// caller implementing the server store has to name both.
pub use crate::oauth::provider::McpOAuthStateStore;
use crate::oauth::types::{
    AuthorizationServerMetadata, OAuthClientInformationFull, OAuthClientMetadata, host_name,
};

/// Client settings of one MCP server, usually from the application's configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpOAuthSettings {
    /// Pre-registered client id. Without it, sign-in uses a Client ID Metadata Document or
    /// registers a client.
    pub client_id: Option<String>,
    /// Already resolved.
    pub client_secret: Option<String>,
    /// Port of the loopback callback server, for clients registered with a fixed redirect URI.
    /// Without `callback_url`, the redirect URI is `http://127.0.0.1:<port>/callback`. Only
    /// [`listen_for_loopback_sign_in`](crate::oauth::loopback::listen_for_loopback_sign_in) and the
    /// redirect URI of refreshes use it; the two halves of a sign-in take theirs from the caller.
    pub callback_port: Option<u16>,
    /// Loopback redirect URI registered for `client_id`, for example
    /// `http://localhost:8080/oauth/callback`. Without a port, the callback server listens on
    /// `callback_port` or a free port, which is added to the URI (RFC 8252). Default:
    /// `http://127.0.0.1/callback`. Like `callback_port`, only the loopback listener and refreshes
    /// use it.
    pub callback_url: Option<String>,
    /// Scopes to request, separated by spaces. Default: the scopes the server advertises.
    pub scope: Option<String>,
    /// `client_name` for dynamic client registration. Default: the application's client name.
    pub client_name: Option<String>,
    /// How to identify without `client_id`.
    pub client_registration: ClientRegistration,
    /// Authorization server metadata document to use instead of discovery through the server, for
    /// servers that advertise a wrong authorization server or none. It is trusted as configured.
    pub auth_server_metadata_url: Option<String>,
}

/// How the client identifies itself without a `client_id`, `McpOAuthSettings.clientRegistration`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClientRegistration {
    /// A Client ID Metadata Document when the authorization server supports them for public
    /// clients and the documents list the redirect URI, otherwise dynamic client registration.
    #[default]
    Auto,
    /// Always dynamic client registration.
    Dcr,
    /// Always the document; sign-in fails without support.
    Cimd,
}

impl ClientRegistration {
    /// The setting's spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dcr => "dcr",
            Self::Cimd => "cimd",
        }
    }

    /// The setting from its spelling. An unrecognised value is not `auto`, so the original treats it
    /// like a request to register, which is what [`Self::Dcr`] does.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "auto" => Self::Auto,
            "cimd" => Self::Cimd,
            _ => Self::Dcr,
        }
    }
}

/// The Client ID Metadata Documents an application publishes: `<baseUrl>/client.json`, and for each
/// MCP server `<baseUrl>/<callback ID>/client.json`, whose redirect URIs carry the path
/// `<path>/<callback ID>`.
#[derive(Clone)]
pub struct McpClientMetadataDocuments {
    /// For example `https://pi.dev/oauth`.
    pub base_url: String,
    lists_redirect_url: Arc<dyn Fn(&str) -> bool + Send + Sync>,
}

impl McpClientMetadataDocuments {
    /// Documents under `base_url`, listing the redirect URIs `lists_redirect_url` accepts. Loopback
    /// redirect URIs match on any port (RFC 8252), which is what the predicate carries.
    #[must_use]
    pub fn new(
        base_url: impl Into<String>,
        lists_redirect_url: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            lists_redirect_url: Arc::new(lists_redirect_url),
        }
    }

    /// Whether the documents list `redirect_url`.
    #[must_use]
    pub fn lists_redirect_url(&self, redirect_url: &str) -> bool {
        (self.lists_redirect_url)(redirect_url)
    }
}

impl std::fmt::Debug for McpClientMetadataDocuments {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpClientMetadataDocuments")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

/// State store of one MCP server, with a lock that keeps other processes from refreshing at the
/// same time.
#[async_trait::async_trait]
pub trait McpOAuthServerStore: McpOAuthStateStore {
    /// Run `work` while no other process refreshes the server's tokens. Not reentrant: the sign-in
    /// and the auth provider take it themselves, so never call them from `work`. Report
    /// [`OAuthError::RefreshLockBusy`] when another process holds the lock for the whole wait: the
    /// sign-in then goes to the browser step. Any other error fails the sign-in or refresh.
    ///
    /// The work is boxed because it must own clones of everything it touches: the lock is held by a
    /// different task than the one that builds the future.
    async fn with_refresh_lock(
        &self,
        work: Box<dyn FnOnce() -> RefreshWork + Send>,
    ) -> Result<(), McpError>;
}

/// The future a refresh lock runs.
pub type RefreshWork =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), McpError>> + Send>>;

/// The OAuth client of one MCP server: where its state lives, its settings, and the application's
/// identity.
#[derive(Clone)]
pub struct McpOAuthClientOptions {
    pub server_url: String,
    pub store: Arc<dyn McpOAuthServerStore>,
    pub settings: McpOAuthSettings,
    /// `client_name` for dynamic client registration unless `settings.client_name` names another:
    /// the application.
    pub client_name: String,
    /// Omitted: dynamic client registration only.
    pub client_metadata_documents: Option<McpClientMetadataDocuments>,
}

impl std::fmt::Debug for McpOAuthClientOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpOAuthClientOptions")
            .field("server_url", &self.server_url)
            .field("settings", &self.settings)
            .field("client_name", &self.client_name)
            .field("client_metadata_documents", &self.client_metadata_documents)
            .finish_non_exhaustive()
    }
}

/// An [`McpOAuthProvider`] for the client, redirecting to `redirect_url` or the document's variant
/// of it.
#[must_use]
pub fn create_oauth_client_provider(
    options: &McpOAuthClientOptions,
    redirect_url: &str,
    on_redirect: RedirectHandler,
) -> McpOAuthProvider {
    let documents = options.client_metadata_documents.clone();
    let settings = options.settings.clone();
    let server_url = options.server_url.clone();
    let document_redirect = redirect_url.to_string();
    let document_resolver: Option<crate::oauth::provider::MetadataDocumentResolver> =
        if offers_client_metadata_document(&settings, documents.as_ref(), redirect_url) {
            let documents = documents.clone();
            Some(Arc::new(
                move |metadata: Option<&AuthorizationServerMetadata>| {
                    let Some(documents) = documents.as_ref() else {
                        return Ok(None);
                    };
                    if !documents.lists_redirect_url(&document_redirect) {
                        return Err(McpError::transport(format!(
                            "oauth.clientRegistration \"cimd\" needs Client ID Metadata Documents that list the redirect URI {document_redirect}"
                        )));
                    }
                    let document = client_metadata_document(
                        &server_url,
                        &document_redirect,
                        metadata,
                        &documents.base_url,
                    );
                    if document.is_none()
                        && settings.client_registration == ClientRegistration::Cimd
                    {
                        return Err(McpError::transport(
                            "The authorization server does not support Client ID Metadata Documents for public clients; remove oauth.clientRegistration \"cimd\"",
                        ));
                    }
                    Ok(document)
                },
            ))
        } else {
            None
        };
    let mut client_metadata = OAuthClientMetadata {
        client_name: Some(
            settings
                .client_name
                .clone()
                .unwrap_or_else(|| options.client_name.clone()),
        ),
        redirect_uris: vec![redirect_url.to_string()],
        grant_types: Some(vec![
            "authorization_code".to_string(),
            "refresh_token".to_string(),
        ]),
        response_types: Some(vec!["code".to_string()]),
        ..OAuthClientMetadata::default()
    };
    client_metadata.scope = settings.scope.clone();
    let server = Url::parse(&options.server_url).unwrap_or_else(|_| {
        // A URL that parses as a string but not as a URL has no host to scope the state to; the
        // flow rejects it before it reaches the server, so an empty base keeps the provider usable.
        Url::parse("http://invalid").expect("a literal URL parses")
    });
    McpOAuthProvider::new(McpOAuthProviderOptions {
        server_url: server,
        redirect_url: redirect_url.to_string(),
        client_metadata,
        client_metadata_document: document_resolver,
        client_id: settings.client_id.clone(),
        client_secret: settings.client_secret.clone(),
        store: Some(
            Arc::new(McpServerStoreAdapter(options.store.clone())) as Arc<dyn McpOAuthStateStore>
        ),
        on_redirect,
    })
}

/// A server store as the state store the provider takes.
struct McpServerStoreAdapter(Arc<dyn McpOAuthServerStore>);

#[async_trait::async_trait]
impl McpOAuthStateStore for McpServerStoreAdapter {
    async fn load(&self) -> Result<Option<crate::oauth::flow::OAuthState>, McpError> {
        self.0.load().await
    }

    async fn save(&self, state: crate::oauth::flow::OAuthState) -> Result<(), McpError> {
        self.0.save(state).await
    }
}

/// Whether the client may identify with a Client ID Metadata Document instead of registering.
/// `Auto` registers when the user asked for a client name or the documents do not list the redirect
/// URI.
#[must_use]
pub fn offers_client_metadata_document(
    settings: &McpOAuthSettings,
    documents: Option<&McpClientMetadataDocuments>,
    redirect_url: &str,
) -> bool {
    match settings.client_registration {
        ClientRegistration::Cimd => true,
        ClientRegistration::Dcr => false,
        ClientRegistration::Auto => {
            settings.client_id.is_none()
                && settings.client_name.is_none()
                && documents.is_some_and(|documents| documents.lists_redirect_url(redirect_url))
        }
    }
}

/// The Client ID Metadata Document to use, chosen like Codex chooses its own, or `None` when the
/// authorization server does not support documents for public clients. Without the `iss` parameter
/// in authorization responses (RFC 9207), the redirect URI and the document are specific to the MCP
/// server, so a response cannot be mixed up with one from another authorization server (RFC 9700
/// section 4.4.2.2).
fn client_metadata_document(
    server_url: &str,
    redirect_url: &str,
    metadata: Option<&AuthorizationServerMetadata>,
    base_url: &str,
) -> Option<OAuthClientMetadataDocument> {
    let metadata = metadata?;
    let supports_none = metadata
        .token_endpoint_auth_methods_supported
        .as_ref()
        .is_some_and(|methods| methods.iter().any(|method| method == "none"));
    if !metadata.client_id_metadata_document_supported || !supports_none {
        return None;
    }
    if metadata.authorization_response_iss_parameter_supported {
        return Some(OAuthClientMetadataDocument {
            url: format!("{base_url}/client.json"),
            redirect_url: redirect_url.to_string(),
        });
    }
    let mut redirect = Url::parse(redirect_url).ok()?;
    redirect.set_path(&server_specific_path(redirect.path(), server_url));
    Some(OAuthClientMetadataDocument {
        url: format!("{base_url}/{}/client.json", callback_id(server_url)?),
        redirect_url: redirect.to_string(),
    })
}

/// The path of the redirect URI of a server-specific Client ID Metadata Document:
/// `<path>/<callback ID>`.
#[must_use]
pub fn server_specific_path(path: &str, server_url: &str) -> String {
    let path = path.strip_suffix('/').unwrap_or(path);
    match callback_id(server_url) {
        Some(id) => format!("{path}/{id}"),
        None => path.to_string(),
    }
}

/// 12 characters identifying an MCP server URL in callback paths, computed like Codex does:
/// `base64url` of the first 9 bytes of `sha256(url.href)`.
#[must_use]
pub fn callback_id(server_url: &str) -> Option<String> {
    let mut url = Url::parse(server_url).ok()?;
    url.set_fragment(None);
    let digest = Sha256::digest(url.as_str().as_bytes());
    Some(URL_SAFE_NO_PAD.encode(&digest[..9]))
}

/// Redirect URIs a stored client was registered with.
#[must_use]
pub fn registered_redirect_urls(client: Option<&OAuthClientInformationFull>) -> Vec<String> {
    client
        .map(|client| client.redirect_uris.clone())
        .unwrap_or_default()
}

/// Bounds each request to the authorization server, so an unresponsive one cannot hold the refresh
/// lock, delay shutdown, or keep a sign-in waiting for long.
pub const OAUTH_REQUEST_TIMEOUT_MS: u64 = 15_000;

/// `fetch` with [`OAUTH_REQUEST_TIMEOUT_MS`] per request.
///
/// The original combines the caller's `AbortSignal` with the timeout; here the request's own
/// `signal` still reaches the wrapped fetcher, and the timeout only bounds the call that returns the
/// response head — a body stream that stalls is the transport's business, not OAuth's.
#[must_use]
pub fn timed_fetch(fetch: Arc<dyn McpFetch>) -> Arc<dyn McpFetch> {
    Arc::new(TimedFetch {
        inner: fetch,
        timeout: Duration::from_millis(OAUTH_REQUEST_TIMEOUT_MS),
    })
}

/// [`timed_fetch`]'s wrapper.
struct TimedFetch {
    inner: Arc<dyn McpFetch>,
    timeout: Duration,
}

#[async_trait::async_trait]
impl McpFetch for TimedFetch {
    async fn fetch(&self, request: McpHttpRequest) -> Result<McpHttpResponse, McpError> {
        match tokio::time::timeout(self.timeout, self.inner.fetch(request)).await {
            Ok(result) => result,
            Err(_) => Err(McpError::OAuth(OAuthError::Response {
                code: "timeout".into(),
                message: format!(
                    "OAuth request timed out after {}ms",
                    self.timeout.as_millis()
                ),
                error_uri: None,
            })),
        }
    }
}

/// Redirect URI when the settings name none and no client is stored.
pub const DEFAULT_REDIRECT_URL: &str = "http://127.0.0.1/callback";

/// The host the loopback callback server listens on by default.
pub const CALLBACK_HOST: &str = "127.0.0.1";

/// The path the loopback callback server serves by default.
pub const CALLBACK_PATH: &str = "/callback";

/// Where the loopback callback server listens and the redirect URI it serves, from `callbackUrl` and
/// `callbackPort`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopbackSettings {
    /// The redirect URI, without the port unless one is configured.
    pub url: String,
    /// Address to listen on.
    pub host: String,
    /// Host name in the redirect URI.
    pub redirect_host: String,
    pub port: Option<u16>,
    pub path: String,
    /// The exact redirect URI, when the port is fixed.
    pub fixed_redirect_url: Option<String>,
}

/// The loopback callback settings of `settings`.
///
/// # Errors
///
/// Returns a transport error when `callback_url` is not a URL; the original's `new URL()` throws
/// there too.
pub fn loopback_settings(settings: &McpOAuthSettings) -> Result<LoopbackSettings, McpError> {
    let configured = settings
        .callback_url
        .clone()
        .unwrap_or_else(|| DEFAULT_REDIRECT_URL.to_string());
    let mut url = Url::parse(&configured)
        .map_err(|_| McpError::transport(format!("Invalid oauth.callbackUrl {configured}")))?;
    let address = host_name(&url)
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = url.port().or(settings.callback_port);
    let mut fixed_redirect_url = None;
    if url.port().is_some() {
        // A configured URI with a port is sent exactly as written, since servers compare it as a
        // string.
        fixed_redirect_url = settings.callback_url.clone();
    } else if let Some(port) = port {
        let _ = url.set_port(Some(port));
        fixed_redirect_url = Some(url.to_string());
    }
    Ok(LoopbackSettings {
        url: configured,
        // `localhost` is served on 127.0.0.1; browsers fall back to it when ::1 refuses.
        host: if address == "localhost" {
            CALLBACK_HOST.to_string()
        } else {
            address.clone()
        },
        redirect_host: address,
        port,
        path: url.path().to_string(),
        fixed_redirect_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> McpOAuthSettings {
        McpOAuthSettings::default()
    }

    #[test]
    fn a_loopback_redirect_defaults_to_the_fixed_callback() {
        let loopback = loopback_settings(&settings()).expect("default");
        assert_eq!(loopback.url, "http://127.0.0.1/callback");
        assert_eq!(loopback.host, "127.0.0.1");
        assert_eq!(loopback.redirect_host, "127.0.0.1");
        assert_eq!(loopback.port, None);
        assert_eq!(loopback.path, "/callback");
        assert_eq!(loopback.fixed_redirect_url, None);
    }

    #[test]
    fn a_configured_port_fills_in_the_redirect_uri() {
        let loopback = loopback_settings(&McpOAuthSettings {
            callback_port: Some(8080),
            ..settings()
        })
        .expect("loopback");
        assert_eq!(loopback.port, Some(8080));
        assert_eq!(
            loopback.fixed_redirect_url.as_deref(),
            Some("http://127.0.0.1:8080/callback")
        );
    }

    #[test]
    fn a_configured_url_with_a_port_is_sent_verbatim() {
        let loopback = loopback_settings(&McpOAuthSettings {
            callback_url: Some("http://localhost:9999/oauth/callback".into()),
            callback_port: Some(8080),
            ..settings()
        })
        .expect("loopback");
        assert_eq!(loopback.host, "127.0.0.1");
        assert_eq!(loopback.redirect_host, "localhost");
        assert_eq!(loopback.port, Some(9999));
        assert_eq!(
            loopback.fixed_redirect_url.as_deref(),
            Some("http://localhost:9999/oauth/callback")
        );
        assert_eq!(loopback.path, "/oauth/callback");
    }

    #[test]
    fn a_callback_id_is_twelve_base64url_characters_of_the_url_hash() {
        let id = callback_id("https://mcp.example/mcp#fragment").expect("id");
        assert_eq!(id.len(), 12);
        // The fragment is dropped before hashing, as `url.hash = ""` does.
        assert_eq!(id, callback_id("https://mcp.example/mcp").expect("id"));
        assert_eq!(
            server_specific_path("/callback", "https://mcp.example/mcp"),
            format!("/callback/{id}")
        );
        assert_eq!(
            server_specific_path("/", "https://mcp.example"),
            format!(
                "/{id_of_root}",
                id_of_root = callback_id("https://mcp.example").expect("id")
            )
        );
    }

    #[test]
    fn a_document_is_offered_only_for_public_clients_with_none() {
        let documents = McpClientMetadataDocuments::new("https://pi.dev/oauth", |url| {
            url.starts_with("http://127.0.0.1")
        });
        assert!(offers_client_metadata_document(
            &settings(),
            Some(&documents),
            "http://127.0.0.1:1/callback"
        ));
        // A requested client name means the user asked for a registration.
        assert!(!offers_client_metadata_document(
            &McpOAuthSettings {
                client_name: Some("x".into()),
                ..settings()
            },
            Some(&documents),
            "http://127.0.0.1:1/callback"
        ));
        assert!(!offers_client_metadata_document(
            &settings(),
            Some(&documents),
            "https://app.example/callback"
        ));
        // `cimd` always asks, so the sign-in can report the missing support.
        assert!(offers_client_metadata_document(
            &McpOAuthSettings {
                client_registration: ClientRegistration::Cimd,
                ..settings()
            },
            None,
            "https://app.example/callback"
        ));
    }

    #[test]
    fn a_server_specific_document_needs_the_server_path_without_iss() {
        let metadata = AuthorizationServerMetadata {
            client_id_metadata_document_supported: true,
            token_endpoint_auth_methods_supported: Some(vec!["none".into()]),
            ..Default::default()
        };
        let document = client_metadata_document(
            "https://mcp.example/mcp",
            "http://127.0.0.1:1234/callback",
            Some(&metadata),
            "https://pi.dev/oauth",
        )
        .expect("document");
        let id = callback_id("https://mcp.example/mcp").expect("id");
        assert_eq!(
            document.url,
            format!("https://pi.dev/oauth/{id}/client.json")
        );
        assert_eq!(
            document.redirect_url,
            format!("http://127.0.0.1:1234/callback/{id}")
        );
        let with_iss = AuthorizationServerMetadata {
            authorization_response_iss_parameter_supported: true,
            ..metadata
        };
        let document = client_metadata_document(
            "https://mcp.example/mcp",
            "http://127.0.0.1:1234/callback",
            Some(&with_iss),
            "https://pi.dev/oauth",
        )
        .expect("document");
        assert_eq!(document.url, "https://pi.dev/oauth/client.json");
        assert_eq!(document.redirect_url, "http://127.0.0.1:1234/callback");
        // A server that does not offer documents for public clients is never identified by one.
        let without_none = AuthorizationServerMetadata {
            token_endpoint_auth_methods_supported: Some(vec!["client_secret_basic".into()]),
            ..with_iss
        };
        assert!(
            client_metadata_document(
                "https://mcp.example",
                "http://127.0.0.1:1/callback",
                Some(&without_none),
                "https://pi.dev/oauth"
            )
            .is_none()
        );
    }
}
