// The auth provider for connections to an OAuth-protected MCP server, from `oauth/auth-provider.ts`.
//
// It sends the stored access token and refreshes it, but never starts a browser flow. When the user
// has to sign in, it fails with [`OAuthError::AuthorizationRequired`], and the application runs
// `start_mcp_sign_in` (`sign_in.rs`).
//
// Many servers rotate refresh tokens, so two refreshes with the same refresh token lose the grant.
// Requests in this process share one refresh, and other processes are kept out by the store's
// refresh lock, held from reading the tokens to saving new ones. Tokens that changed meanwhile
// (another process refreshed them, or the user signed in) are used without refreshing.
//
// ## Divergences
//
//   * **The shared refresh is a gate, not a stored promise.** `refreshing ??= promise` keeps the
//     in-flight promise so concurrent callers await it. Rust cannot name that promise's type without
//     boxing it per call, so callers queue on one `tokio::sync::Mutex` and each re-checks the stored
//     token under it: a caller that arrives after the refresh sees the new token and returns without
//     a request, which is the same outcome.
//   * **The fetcher is injected.** `refreshStoredTokens` defaults to `globalThis.fetch`; here the
//     provider holds an `Arc<dyn McpFetch>` and wraps it in [`timed_fetch`].

use std::sync::Arc;

use tokio::sync::Mutex;

use crate::auth::{AuthProvider, UnauthorizedContext};
use crate::error::{McpError, OAuthError};
use crate::http::McpFetch;
use crate::oauth::client_settings::{
    DEFAULT_REDIRECT_URL, McpClientMetadataDocuments, McpOAuthClientOptions, McpOAuthServerStore,
    McpOAuthSettings, create_oauth_client_provider, loopback_settings, registered_redirect_urls,
    timed_fetch,
};
use crate::oauth::flow::{
    OAuthFlowOptions, OAuthFlowResult, OAuthState, authorize_mcp, parse_www_authenticate,
};
use crate::oauth::provider::epoch_ms;
use crate::oauth::types::OAuthChallenge;

/// An [`AuthProvider`] that can say when its refreshes have finished.
#[async_trait::async_trait]
pub trait McpAuthProvider: AuthProvider {
    /// Resolves when no refresh is running, so shutdown does not drop rotated tokens before they
    /// are saved.
    async fn settled(&self);
}

/// Access tokens this close to expiry are refreshed before they are sent.
pub const REFRESH_SKEW_MS: f64 = 30_000.0;

/// What [`create_mcp_auth_provider`] needs.
pub struct McpAuthProviderOptions {
    /// The server's URL, which the stored state must match.
    pub server_url: String,
    /// The server's credential store.
    pub store: Arc<dyn McpOAuthServerStore>,
    /// The entry's OAuth settings. Called only when a refresh needs them, so a secret that fails to
    /// resolve fails the refresh rather than the connection setup.
    pub settings: Arc<dyn Fn() -> Result<McpOAuthSettings, String> + Send + Sync>,
    /// The application's name, `client_name` for dynamic client registration.
    pub client_name: String,
    /// The application's Client ID Metadata Documents, if it publishes any.
    pub client_metadata_documents: Option<McpClientMetadataDocuments>,
    /// Receives the server's `WWW-Authenticate` challenge, whose resource metadata URL and scope a
    /// sign-in uses.
    pub on_challenge: Arc<dyn Fn(OAuthChallenge) + Send + Sync>,
    /// A redirect URI the application signs in with, such as its https callback route. Refreshing
    /// tokens from a sign-in with a Client ID Metadata Document needs a redirect URI the documents
    /// list; a refresh never redirects, so any listed one works. Default: the loopback redirect URI
    /// of the settings.
    pub redirect_url: Option<String>,
    /// The fetcher token requests use, wrapped in [`timed_fetch`].
    pub fetch: Arc<dyn McpFetch>,
}

/// Auth provider for MCP connections: sends the stored access token and refreshes it when it is
/// about to expire or after a 401. Fails with [`OAuthError::AuthorizationRequired`] when the user
/// has to sign in, including when the server asks for more scope (`insufficient_scope`).
/// `on_challenge` receives the server's `WWW-Authenticate` challenge so sign-in can use its resource
/// metadata URL and scope.
#[must_use]
pub fn create_mcp_auth_provider(options: McpAuthProviderOptions) -> Arc<dyn McpAuthProvider> {
    Arc::new(StoreAuthProvider {
        refreshing: Mutex::new(None),
        options,
    })
}

/// The provider behind [`create_mcp_auth_provider`].
struct StoreAuthProvider {
    /// The refresh in flight, shared by every caller so two requests never spend the same refresh
    /// token.
    refreshing: Mutex<Option<Arc<Mutex<()>>>>,
    options: McpAuthProviderOptions,
}

impl StoreAuthProvider {
    /// Replace `stale_token`, the access token that expired or was rejected.
    async fn refresh(
        &self,
        stale_token: Option<String>,
        challenge: Option<OAuthChallenge>,
    ) -> Result<(), McpError> {
        let gate = {
            let mut slot = self.refreshing.lock().await;
            match slot.as_ref() {
                Some(gate) => Arc::clone(gate),
                None => {
                    let gate = Arc::new(Mutex::new(()));
                    *slot = Some(Arc::clone(&gate));
                    gate
                }
            }
        };
        let guard = gate.lock().await;
        let result = self.refresh_under_lock(stale_token, challenge).await;
        // A later call starts its own refresh rather than joining this one.
        {
            let mut slot = self.refreshing.lock().await;
            if slot
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &gate))
            {
                *slot = None;
            }
        }
        drop(guard);
        result
    }

    /// The refresh, with the process-wide gate held.
    async fn refresh_under_lock(
        &self,
        stale_token: Option<String>,
        challenge: Option<OAuthChallenge>,
    ) -> Result<(), McpError> {
        let state = self.options.store.load().await?;
        let current = state
            .as_ref()
            .and_then(|state| state.tokens.as_ref())
            .map(|tokens| tokens.access_token.clone());
        if current != stale_token {
            // Another process, or a sign-in, replaced the token.
            return Ok(());
        }
        let Some(state) = state else {
            return Err(McpError::OAuth(OAuthError::AuthorizationRequired));
        };
        if state
            .tokens
            .as_ref()
            .and_then(|tokens| tokens.refresh_token.as_ref())
            .is_none()
        {
            return Err(McpError::OAuth(OAuthError::AuthorizationRequired));
        }
        let settings = (self.options.settings)().map_err(McpError::Transport)?;
        let client = McpOAuthClientOptions {
            server_url: self.options.server_url.clone(),
            store: Arc::clone(&self.options.store),
            settings,
            client_name: self.options.client_name.clone(),
            client_metadata_documents: self.options.client_metadata_documents.clone(),
        };
        let result = refresh_stored_tokens(
            &client,
            &state,
            &RefreshOptions {
                fetch: Arc::clone(&self.options.fetch),
                challenge,
                redirect_url: self.options.redirect_url.clone(),
            },
        )
        .await?;
        if result == OAuthFlowResult::Redirect {
            return Err(McpError::OAuth(OAuthError::AuthorizationRequired));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl AuthProvider for StoreAuthProvider {
    async fn token(&self) -> Result<Option<String>, McpError> {
        let state = self.options.store.load().await?;
        let token = state
            .as_ref()
            .and_then(|state| state.tokens.as_ref())
            .map(|tokens| tokens.access_token.clone());
        let expired = state
            .as_ref()
            .and_then(|state| state.tokens_expire_at)
            .is_some_and(|expires_at| expires_at - REFRESH_SKEW_MS <= epoch_ms());
        let has_refresh = state
            .as_ref()
            .and_then(|state| state.tokens.as_ref())
            .is_some_and(|tokens| tokens.refresh_token.is_some());
        if !expired || !has_refresh {
            return Ok(token);
        }
        // Failures fall through: the request goes out with the old token and a 401 decides what
        // happens.
        let _ = self.refresh(token, None).await;
        Ok(self
            .options
            .store
            .load()
            .await?
            .and_then(|state| state.tokens.map(|tokens| tokens.access_token)))
    }

    async fn on_unauthorized(&self, context: UnauthorizedContext) -> Result<(), McpError> {
        let challenge = parse_www_authenticate(context.www_authenticate());
        (self.options.on_challenge)(challenge.clone());
        // A refresh keeps the granted scope, so more scope needs a new sign-in.
        if challenge.error.as_deref() == Some("insufficient_scope") {
            return Err(McpError::OAuth(OAuthError::AuthorizationRequired));
        }
        self.refresh(context.token.clone(), Some(challenge)).await
    }
}

#[async_trait::async_trait]
impl McpAuthProvider for StoreAuthProvider {
    async fn settled(&self) {
        let gate = self.refreshing.lock().await.clone();
        if let Some(gate) = gate {
            let _guard = gate.lock().await;
        }
    }
}

/// What [`refresh_stored_tokens`] may use.
pub struct RefreshOptions {
    /// The fetcher, wrapped in [`timed_fetch`].
    pub fetch: Arc<dyn McpFetch>,
    pub challenge: Option<OAuthChallenge>,
    /// A redirect URI the application signs in with, tried before the loopback ones.
    pub redirect_url: Option<String>,
}

/// Refresh the tokens of `state` with the stored client (or the document it signed in with), or
/// report [`OAuthFlowResult::Redirect`] when that is not possible. `options.redirect_url` is a
/// redirect URI the application signs in with, tried before the loopback ones of the settings and
/// the stored client. Never registers a client or prepares an authorization request, so a pending
/// sign-in stays usable. Call while holding the store's refresh lock. Not cancellable: a refresh the
/// server answered may have rotated the refresh token, so its answer must be saved.
///
/// # Errors
///
/// Whatever the flow reports: a rejected client, an insecure endpoint, or a network failure.
pub async fn refresh_stored_tokens(
    client: &McpOAuthClientOptions,
    state: &OAuthState,
    options: &RefreshOptions,
) -> Result<OAuthFlowResult, McpError> {
    // Refreshing never redirects the user; the redirect URI only decides whether tokens without a
    // stored client can be refreshed with a Client ID Metadata Document, so any URI the documents
    // list works.
    let loopback = loopback_settings(&client.settings)?;
    let registered = registered_redirect_urls(state.client_information.as_ref())
        .into_iter()
        .next();
    let candidates = [
        options.redirect_url.clone(),
        loopback.fixed_redirect_url,
        registered,
    ];
    let redirect_url = candidates
        .into_iter()
        .flatten()
        .find(|url| {
            client
                .client_metadata_documents
                .as_ref()
                .is_some_and(|documents| documents.lists_redirect_url(url))
        })
        .unwrap_or_else(|| DEFAULT_REDIRECT_URL.to_string());
    authorize_mcp(
        &create_oauth_client_provider(client, &redirect_url, Arc::new(|_: &url::Url| Ok(()))),
        &OAuthFlowOptions {
            server_url: Some(client.server_url.clone()),
            resource_metadata_url: options
                .challenge
                .as_ref()
                .and_then(|challenge| challenge.resource_metadata_url.clone()),
            authorization_server_metadata_url: client
                .settings
                .auth_server_metadata_url
                .as_deref()
                .and_then(|url| url::Url::parse(url).ok()),
            fetch: Some(timed_fetch(Arc::clone(&options.fetch))),
            refresh_only: true,
            ..OAuthFlowOptions::default()
        },
    )
    .await
}
