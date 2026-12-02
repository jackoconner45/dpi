// The stateful OAuth provider for one exact MCP server URL, from `oauth/provider.ts`.
//
// A provider is three things: a state store (credentials between steps), the client metadata of this
// application, and a store of the `state` and PKCE verifier that belong to one pending authorization.
// Stored state for another server URL is ignored, so credentials never leak across servers. Writes are
// serialised through a mutex, so two concurrent refreshes cannot interleave a read and a write and
// lose a rotated refresh token.

use std::sync::Arc;

use tokio::sync::Mutex;

use crate::error::McpError;
use crate::oauth::flow::OAuthState;
use crate::oauth::flow::{CredentialKind, OAuthClientMetadataDocument, OAuthClientProvider};
use crate::oauth::types::{
    AuthorizationServerMetadata, OAuthClientInformationFull, OAuthClientMetadata,
    OAuthDiscoveryState, OAuthTokens,
};

/// Where one server's OAuth state lives. A caller injects durable storage; a memory store is the
/// default so a short-lived client works with no setup.
#[async_trait::async_trait]
pub trait McpOAuthStateStore: Send + Sync {
    async fn load(&self) -> Result<Option<OAuthState>, McpError>;
    async fn save(&self, state: OAuthState) -> Result<(), McpError>;
}

/// The default store: the state lives in this process only.
#[derive(Default)]
pub struct MemoryOAuthStateStore {
    value: Mutex<Option<OAuthState>>,
}

impl MemoryOAuthStateStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait::async_trait]
impl McpOAuthStateStore for MemoryOAuthStateStore {
    async fn load(&self) -> Result<Option<OAuthState>, McpError> {
        Ok(self.value.lock().await.clone())
    }

    async fn save(&self, state: OAuthState) -> Result<(), McpError> {
        *self.value.lock().await = Some(state);
        Ok(())
    }
}

/// Builds the Client ID Metadata Document to identify as, or `None` to register.
pub type MetadataDocumentResolver = Arc<
    dyn Fn(
            Option<&AuthorizationServerMetadata>,
        ) -> Result<Option<OAuthClientMetadataDocument>, McpError>
        + Send
        + Sync,
>;

/// Called with the authorization URL, which the application opens.
pub type RedirectHandler = Arc<dyn Fn(&url::Url) -> Result<(), McpError> + Send + Sync>;

/// How to build a provider.
pub struct McpOAuthProviderOptions {
    pub server_url: url::Url,
    pub redirect_url: String,
    pub client_metadata: OAuthClientMetadata,
    /// See [`OAuthClientProvider::client_metadata_document`].
    pub client_metadata_document: Option<MetadataDocumentResolver>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub store: Option<Arc<dyn McpOAuthStateStore>>,
    /// Called with the authorization URL, which the application opens.
    pub on_redirect: RedirectHandler,
}

/// The default stateful provider for one exact MCP server URL.
pub struct McpOAuthProvider {
    server_url: String,
    redirect_url: String,
    client_metadata: OAuthClientMetadata,
    client_metadata_document: Option<MetadataDocumentResolver>,
    configured_client: Option<OAuthClientInformationFull>,
    store: Arc<dyn McpOAuthStateStore>,
    on_redirect: RedirectHandler,
    /// Serialises read-modify-write cycles, which is what keeps a rotated refresh token from being
    /// lost by a slower concurrent write.
    writes: Mutex<()>,
}

impl McpOAuthProvider {
    /// A provider for `options`.
    pub fn new(mut options: McpOAuthProviderOptions) -> Self {
        let metadata = &mut options.client_metadata;
        if metadata.token_endpoint_auth_method.is_none() {
            metadata.token_endpoint_auth_method = Some(
                if options.client_secret.is_some() {
                    "client_secret_post"
                } else {
                    "none"
                }
                .to_string(),
            );
        }
        Self {
            server_url: options.server_url.to_string(),
            redirect_url: options.redirect_url.clone(),
            client_metadata: metadata.clone(),
            client_metadata_document: options.client_metadata_document,
            configured_client: options
                .client_id
                .map(|client_id| OAuthClientInformationFull {
                    client_id,
                    client_secret: options.client_secret.clone(),
                    ..Default::default()
                }),
            store: options
                .store
                .unwrap_or_else(|| Arc::new(MemoryOAuthStateStore::new())),
            on_redirect: options.on_redirect,
            writes: Mutex::new(()),
        }
    }

    /// A provider whose client metadata already carries `redirect_uris`, `grant_types`,
    /// `response_types` and the auth method, as the original's constructor fills them in.
    pub fn with_defaults(
        server_url: url::Url,
        redirect_url: String,
        mut client_metadata: OAuthClientMetadata,
        client_id: Option<String>,
        client_secret: Option<String>,
        on_redirect: RedirectHandler,
    ) -> Self {
        if client_metadata.redirect_uris.is_empty() {
            client_metadata.redirect_uris = vec![redirect_url.clone()];
        }
        if client_metadata.grant_types.is_none() {
            client_metadata.grant_types =
                Some(vec!["authorization_code".into(), "refresh_token".into()]);
        }
        if client_metadata.response_types.is_none() {
            client_metadata.response_types = Some(vec!["code".into()]);
        }
        Self::new(McpOAuthProviderOptions {
            server_url,
            redirect_url,
            client_metadata,
            client_metadata_document: None,
            client_id,
            client_secret,
            store: None,
            on_redirect,
        })
    }

    /// The stored state, or an empty one for this server.
    async fn load(&self) -> Result<OAuthState, McpError> {
        let stored = self.store.load().await?;
        Ok(match stored {
            Some(state) if state.server_url == self.server_url => state,
            _ => OAuthState {
                server_url: self.server_url.clone(),
                ..Default::default()
            },
        })
    }

    /// Read, change and write the state while holding the write lock.
    async fn update(&self, update: impl FnOnce(&mut OAuthState)) -> Result<(), McpError> {
        let _guard = self.writes.lock().await;
        let mut state = self.load().await?;
        update(&mut state);
        self.store.save(state).await
    }

    /// The `state` parameter of a pending authorization, creating one if there is none.
    pub async fn oauth_state(&self) -> Result<String, McpError> {
        if let Some(existing) = self.load().await?.oauth_state {
            return Ok(existing);
        }
        let state = hex(&crate::oauth::flow::random_bytes(32));
        {
            let _guard = self.writes.lock().await;
            let mut current = self.load().await?;
            if let Some(existing) = &current.oauth_state {
                return Ok(existing.clone());
            }
            current.oauth_state = Some(state.clone());
            self.store.save(current).await?;
        }
        Ok(state)
    }

    /// The stored tokens, when they are still valid.
    pub async fn tokens(&self) -> Result<Option<OAuthTokens>, McpError> {
        Ok(self.load().await?.tokens)
    }

    /// When the access token expires, in milliseconds since the epoch.
    pub async fn tokens_expire_at(&self) -> Result<Option<f64>, McpError> {
        Ok(self.load().await?.tokens_expire_at)
    }

    /// Drop a stored authorization.
    pub async fn forget(&self, kind: CredentialKind) -> Result<(), McpError> {
        self.invalidate_credentials(kind).await
    }

    /// Drop the pending authorization's `state` and verifier, which is what a completed or abandoned
    /// sign-in does.
    pub async fn reset_authorization(&self) -> Result<(), McpError> {
        self.update(|state| {
            state.oauth_state = None;
            state.code_verifier = None;
        })
        .await
    }
}

/// `Buffer.from(bytes).toString("hex")`.
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[async_trait::async_trait]
impl OAuthClientProvider for McpOAuthProvider {
    fn redirect_url(&self) -> &str {
        &self.redirect_url
    }

    fn client_metadata(&self) -> OAuthClientMetadata {
        self.client_metadata.clone()
    }

    fn client_metadata_document(
        &self,
        metadata: Option<&AuthorizationServerMetadata>,
    ) -> Result<Option<OAuthClientMetadataDocument>, McpError> {
        match &self.client_metadata_document {
            Some(resolve) => resolve(metadata),
            None => Ok(None),
        }
    }

    async fn state(&self) -> Result<Option<String>, McpError> {
        self.oauth_state().await.map(Some)
    }

    async fn client_information(&self) -> Result<Option<OAuthClientInformationFull>, McpError> {
        match &self.configured_client {
            Some(client) => Ok(Some(client.clone())),
            None => Ok(self.load().await?.client_information),
        }
    }

    async fn save_client_information(
        &self,
        information: OAuthClientInformationFull,
    ) -> Result<(), McpError> {
        if self.configured_client.is_some() {
            return Ok(());
        }
        self.update(|state| state.client_information = Some(information))
            .await
    }

    async fn tokens(&self) -> Result<Option<OAuthTokens>, McpError> {
        Ok(self.load().await?.tokens)
    }

    async fn save_tokens(&self, tokens: OAuthTokens) -> Result<(), McpError> {
        // In milliseconds, from `expires_in` at the time the token was saved.
        let expires_at = tokens
            .expires_in
            .map(|seconds| epoch_ms() + seconds * 1000.0);
        self.update(|state| {
            state.tokens_expire_at = expires_at;
            state.tokens = Some(tokens);
        })
        .await
    }

    async fn redirect_to_authorization(&self, url: &url::Url) -> Result<(), McpError> {
        let on_redirect = Arc::clone(&self.on_redirect);
        on_redirect(url)
    }

    async fn save_code_verifier(&self, verifier: &str) -> Result<(), McpError> {
        self.update(|state| state.code_verifier = Some(verifier.to_string()))
            .await
    }

    async fn code_verifier(&self) -> Result<String, McpError> {
        match self.load().await?.code_verifier {
            Some(verifier) => Ok(verifier),
            None => Err(McpError::transport("No OAuth PKCE code verifier is stored")),
        }
    }

    async fn invalidate_credentials(&self, kind: CredentialKind) -> Result<(), McpError> {
        self.update(|state| match kind {
            CredentialKind::All => {
                state.client_information = None;
                state.tokens = None;
                state.tokens_expire_at = None;
                state.code_verifier = None;
                state.discovery = None;
                state.oauth_state = None;
            }
            CredentialKind::Client => state.client_information = None,
            CredentialKind::Tokens => {
                state.tokens = None;
                state.tokens_expire_at = None;
            }
            CredentialKind::Verifier => state.code_verifier = None,
            CredentialKind::Discovery => state.discovery = None,
        })
        .await
    }

    async fn save_discovery_state(&self, discovery: OAuthDiscoveryState) -> Result<(), McpError> {
        self.update(|state| state.discovery = Some(discovery)).await
    }

    async fn discovery_state(&self) -> Result<Option<OAuthDiscoveryState>, McpError> {
        Ok(self.load().await?.discovery)
    }
}

/// `Date.now()`.
pub fn epoch_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}
