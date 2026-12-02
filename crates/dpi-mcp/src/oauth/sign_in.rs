// Sign-in to an OAuth-protected MCP server, from `oauth/sign-in.ts`.
//
// The sign-in is two halves so an application can complete it in another request with the same state
// store: [`start_mcp_sign_in`] refreshes the stored tokens when it can, or else prepares the browser
// step and returns the authorization URL; [`complete_mcp_sign_in`] exchanges the authorization code.
// The code arrives through a loopback callback server (`loopback.rs`), the application's own https
// callback route, or a redirect URL the user pastes.
//
// A refresh keeps the granted scope, so a server asking for more (`insufficient_scope`) skips it and
// goes to the browser with the old scopes merged into the challenged ones (SEP-2350).
//
// ## Divergences
//
//   * **The fetcher is an argument.** JavaScript's `flowOptions` uses `timedFetch()` over the global
//     fetch; here `McpSignInOptions.fetch` supplies it, so a test can script the authorization
//     server without a socket. It is still wrapped in [`timed_fetch`](crate::oauth::client_settings::timed_fetch),
//     which is the request bound the original relies on.
//   * **The refresh is spawned, not merely awaited.** `AbortSignal` in JavaScript stops *waiting*
//     for a promise without cancelling it, so a refresh the server answered still saves its tokens.
//     Dropping a Rust future cancels it, so the refresh runs on its own task and an abort only stops
//     this function waiting for it.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use url::Url;

use crate::abort::AbortSignal;
use crate::error::{McpError, OAuthError};
use crate::http::McpFetch;
use crate::oauth::callback::OAuthCallback;
use crate::oauth::client_settings::{
    ClientRegistration, McpClientMetadataDocuments, McpOAuthClientOptions, McpOAuthServerStore,
    McpOAuthSettings, create_oauth_client_provider, offers_client_metadata_document,
    registered_redirect_urls, timed_fetch,
};
use crate::oauth::flow::{
    OAuthFlowOptions, OAuthFlowResult, OAuthState, authorize_mcp, step_up_scope,
};
use crate::oauth::types::OAuthChallenge;

/// Options of both halves of a sign-in. Pass the same values to [`start_mcp_sign_in`] and
/// [`complete_mcp_sign_in`].
#[derive(Clone)]
pub struct McpSignInOptions {
    pub server_url: String,
    pub store: Arc<dyn McpOAuthServerStore>,
    pub settings: McpOAuthSettings,
    /// The application's name, `client_name` for dynamic client registration.
    pub client_name: String,
    pub client_metadata_documents: Option<McpClientMetadataDocuments>,
    /// Redirect URI chosen by the caller: a loopback one
    /// ([`listen_for_loopback_sign_in`](crate::oauth::loopback::listen_for_loopback_sign_in)) or an
    /// https callback route of the application. Pass the same one to both halves: the authorization
    /// request may use a variant specific to the MCP server
    /// ([`McpSignInRedirect::redirect_url`]), which the flow derives from it.
    pub redirect_url: String,
    /// The server's challenge that asked for the sign-in; its resource metadata URL and scope apply.
    pub challenge: Option<OAuthChallenge>,
    /// Aborting stops the sign-in at once with [`OAuthError::Cancelled`], also while the start waits
    /// for the store's refresh lock. A refresh already sent still completes and saves its tokens.
    pub signal: Option<AbortSignal>,
    /// The fetcher the flow's requests use, wrapped in a per-request timeout.
    pub fetch: Arc<dyn McpFetch>,
}

impl std::fmt::Debug for McpSignInOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpSignInOptions")
            .field("server_url", &self.server_url)
            .field("settings", &self.settings)
            .field("client_name", &self.client_name)
            .field("redirect_url", &self.redirect_url)
            .field("challenge", &self.challenge)
            .finish_non_exhaustive()
    }
}

impl McpSignInOptions {
    /// The client options both halves build a provider from.
    #[must_use]
    pub fn client_options(&self) -> McpOAuthClientOptions {
        McpOAuthClientOptions {
            server_url: self.server_url.clone(),
            store: Arc::clone(&self.store),
            settings: self.settings.clone(),
            client_name: self.client_name.clone(),
            client_metadata_documents: self.client_metadata_documents.clone(),
        }
    }
}

/// The browser step of a sign-in, from [`start_mcp_sign_in`]. Plain data, so an application can
/// persist it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpSignInRedirect {
    /// Open in the user's browser.
    pub authorization_url: String,
    /// The redirect URI of the authorization request; the authorization response must arrive on it.
    pub redirect_url: String,
    /// The `state` parameter the authorization response must carry.
    pub state: String,
    /// The scope requested, if any. Saved with the tokens when the token response names none.
    pub scope: Option<String>,
}

/// Result of [`start_mcp_sign_in`]: signed in by refreshing the stored tokens, or the browser step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpSignInStart {
    /// The tokens are valid; no browser is needed.
    Authorized,
    /// The user has to visit [`McpSignInRedirect::authorization_url`].
    Redirect(McpSignInRedirect),
}

/// An authorization response: from a callback server, a callback route, or
/// [`response_from_redirect_url`](crate::oauth::loopback::response_from_redirect_url).
pub type McpAuthorizationResponse = OAuthCallback;

/// First half of a sign-in.
///
/// Without a step-up (`insufficient_scope`), it first tries to refresh the stored tokens with the
/// stored client, whatever `redirect_url` is ([`McpSignInStart::Authorized`]). The refresh takes the
/// store's refresh lock, so never call this while holding it; when another process holds the lock
/// for the whole wait ([`OAuthError::RefreshLockBusy`]), the refresh is skipped, and any other
/// failure of the lock fails the sign-in. Otherwise it prepares the browser step: a fresh `state`,
/// and a stored client that cannot use `redirect_url` is dropped with its tokens. Requests to the
/// authorization server are time-limited.
///
/// # Errors
///
/// [`OAuthError::Cancelled`] when `signal` aborts, and whatever the flow reports otherwise.
pub async fn start_mcp_sign_in(options: &McpSignInOptions) -> Result<McpSignInStart, McpError> {
    if options.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
        return Err(McpError::OAuth(OAuthError::Cancelled));
    }
    // A refresh keeps the granted scope; a server asking for more needs the browser step.
    let step_up = options
        .challenge
        .as_ref()
        .and_then(|challenge| challenge.error.as_deref())
        == Some("insufficient_scope");
    if !step_up && refresh_before_sign_in(options).await? {
        return Ok(McpSignInStart::Authorized);
    }
    cancellable(
        options.signal.as_ref(),
        start_browser_step(options, step_up),
    )
    .await
}

/// Refresh the stored tokens, unless `cimd` is to replace a registered client. `true` when the
/// refresh signed in.
async fn refresh_before_sign_in(options: &McpSignInOptions) -> Result<bool, McpError> {
    let store = Arc::clone(&options.store);
    let client = options.client_options();
    let challenge = options.challenge.clone();
    let redirect_url = options.redirect_url.clone();
    let signal = options.signal.clone();
    let fetch = Arc::clone(&options.fetch);
    // Spawned so an abort stops the wait and not the refresh: a refresh the server answered may
    // have rotated the refresh token, and that answer has to be saved.
    let task = tokio::spawn(async move {
        let outcome = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&outcome);
        let inner_signal = signal.clone();
        let lock_store = Arc::clone(&store);
        store
            .with_refresh_lock(Box::new(move || {
                let flag = Arc::clone(&flag);
                let signal = inner_signal.clone();
                let store = lock_store;
                Box::pin(async move {
                    // The lock may arrive after the sign-in was cancelled: return at once, so it is
                    // released.
                    if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                        return Ok(());
                    }
                    let Some(state) = store.load().await? else {
                        return Ok(());
                    };
                    if state
                        .tokens
                        .as_ref()
                        .and_then(|tokens| tokens.refresh_token.as_ref())
                        .is_none()
                    {
                        return Ok(());
                    }
                    if client.settings.client_registration == ClientRegistration::Cimd
                        && state.client_information.is_some()
                        && client.settings.client_id.is_none()
                    {
                        return Ok(());
                    }
                    let result = crate::oauth::auth_provider::refresh_stored_tokens(
                        &client,
                        &state,
                        &crate::oauth::auth_provider::RefreshOptions {
                            fetch: Arc::clone(&fetch),
                            challenge,
                            redirect_url: Some(redirect_url),
                        },
                    )
                    .await?;
                    flag.store(result == OAuthFlowResult::Authorized, Ordering::SeqCst);
                    Ok(())
                })
            }))
            .await?;
        Ok::<bool, McpError>(outcome.load(Ordering::SeqCst))
    });
    let joined = until_aborted(options.signal.as_ref(), task).await?;
    match joined {
        Ok(result) => Ok(result),
        // Another process is refreshing and took too long. The user signs in instead.
        Err(McpError::OAuth(OAuthError::RefreshLockBusy)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The browser step: drop unusable credentials, merge the scopes, and build the authorization URL.
async fn start_browser_step(
    options: &McpSignInOptions,
    step_up: bool,
) -> Result<McpSignInStart, McpError> {
    let stored = options.store.load().await?;
    if let Some(stored) = &stored {
        options
            .store
            .save(state_for_sign_in(stored, options))
            .await?;
    }
    let slot: Arc<Mutex<Option<Url>>> = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&slot);
    let provider = create_oauth_client_provider(
        &options.client_options(),
        &options.redirect_url,
        Arc::new(move |url: &Url| {
            *captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(url.clone());
            Ok(())
        }),
    );
    // A server asking for more scope gets it on top of the configured scope and, since the challenge
    // may list only the missing scopes, on top of the scope granted so far.
    let challenged = options
        .challenge
        .as_ref()
        .and_then(|challenge| challenge.scope.as_deref());
    let stepped_up = step_up.then(|| {
        step_up_scope(
            stored
                .as_ref()
                .and_then(|state| state.tokens.as_ref())
                .and_then(|tokens| tokens.scope.as_deref()),
            challenged,
        )
    });
    let scope = merge_scopes(&[
        options.settings.scope.as_deref(),
        if step_up {
            stepped_up.as_ref().and_then(|scope| scope.as_deref())
        } else {
            challenged
        },
    ]);
    authorize_mcp(&provider, &flow_options(options, scope.clone(), true)).await?;
    let authorization_url = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .ok_or_else(|| McpError::transport("OAuth flow did not produce an authorization URL"))?;
    let requested_scope = query_param(&authorization_url, "scope");
    let redirect_url = query_param(&authorization_url, "redirect_uri")
        .unwrap_or_else(|| options.redirect_url.clone());
    Ok(McpSignInStart::Redirect(McpSignInRedirect {
        authorization_url: authorization_url.to_string(),
        redirect_url,
        state: provider.oauth_state().await?,
        scope: requested_scope,
    }))
}

/// The stored state for a browser step: without the last sign-in's `state`, and without a client
/// that cannot use `redirect_url`, along with its tokens.
fn state_for_sign_in(stored: &OAuthState, options: &McpSignInOptions) -> OAuthState {
    let settings = &options.settings;
    let mut next = stored.clone();
    next.oauth_state = None;
    // A registered client cannot use another redirect URI, and its tokens belong to it. `cimd`
    // replaces a registered client; `auto` keeps it. A Client ID Metadata Document is not stored, so
    // tokens without a stored client belong to the document.
    let keep_client = settings.client_id.is_some()
        || match &stored.client_information {
            Some(client) => {
                settings.client_registration != ClientRegistration::Cimd
                    && registered_redirect_urls(Some(client))
                        .iter()
                        .any(|url| url == &options.redirect_url)
            }
            None => offers_client_metadata_document(
                settings,
                options.client_metadata_documents.as_ref(),
                &options.redirect_url,
            ),
        };
    if !keep_client {
        next.client_information = None;
        next.tokens = None;
        next.tokens_expire_at = None;
    }
    next
}

/// Scopes of both lists, each once.
#[must_use]
pub fn merge_scopes(scopes: &[Option<&str>]) -> Option<String> {
    let mut merged: Vec<&str> = Vec::new();
    for scope in scopes.iter().flatten() {
        for item in scope.split_whitespace().filter(|item| !item.is_empty()) {
            if !merged.contains(&item) {
                merged.push(item);
            }
        }
    }
    (!merged.is_empty()).then(|| merged.join(" "))
}

/// Second half of a sign-in: exchanges the authorization code of `response` and saves the tokens.
/// Pass the options given to [`start_mcp_sign_in`], including its `redirect_url` (not
/// `authorization.redirect_url`). Fails when the response carries another `state`, when another
/// sign-in started with the store since, or when the exchange would use another redirect URI than
/// the authorization request (the options changed). A redirect URL the user pasted goes through
/// [`response_from_redirect_url`](crate::oauth::loopback::response_from_redirect_url) first, which
/// checks its path.
///
/// # Errors
///
/// [`OAuthError::Cancelled`] when `signal` aborts, and the messages above for a response that does
/// not belong to this sign-in.
pub async fn complete_mcp_sign_in(
    options: &McpSignInOptions,
    authorization: &McpSignInRedirect,
    response: &McpAuthorizationResponse,
) -> Result<(), McpError> {
    cancellable(options.signal.as_ref(), async {
        if response.state != authorization.state {
            return Err(McpError::transport(
                "The authorization response belongs to a different sign-in",
            ));
        }
        // The stored PKCE verifier belongs to the latest sign-in; exchanging with it would fail with
        // `invalid_grant`, which discards the stored tokens.
        let stored_state = options
            .store
            .load()
            .await?
            .and_then(|state| state.oauth_state);
        if stored_state.as_deref() != Some(authorization.state.as_str()) {
            return Err(McpError::transport(
                "Another sign-in to this MCP server started since; sign in again",
            ));
        }
        let provider = create_oauth_client_provider(
            &options.client_options(),
            &options.redirect_url,
            Arc::new(|_: &Url| Ok(())),
        );
        let mut flow = flow_options(options, authorization.scope.clone(), true);
        flow.authorization_code = Some(response.code.clone());
        flow.iss = response.iss.clone();
        flow.authorization_redirect_url = Some(authorization.redirect_url.clone());
        authorize_mcp(&provider, &flow).await?;
        Ok(())
    })
    .await
}

/// `authorize_mcp` options of a sign-in.
fn flow_options(
    options: &McpSignInOptions,
    scope: Option<String>,
    skip_refresh: bool,
) -> OAuthFlowOptions {
    OAuthFlowOptions {
        server_url: Some(options.server_url.clone()),
        scope,
        resource_metadata_url: options
            .challenge
            .as_ref()
            .and_then(|challenge| challenge.resource_metadata_url.clone()),
        authorization_server_metadata_url: options
            .settings
            .auth_server_metadata_url
            .as_deref()
            .and_then(|url| Url::parse(url).ok()),
        fetch: Some(timed_fetch(Arc::clone(&options.fetch))),
        skip_refresh,
        ..OAuthFlowOptions::default()
    }
}

/// Run `future`, reporting an abort of `signal` as [`OAuthError::Cancelled`].
///
/// # Errors
///
/// [`OAuthError::Cancelled`] when the signal is or becomes aborted, and whatever `future` reports.
pub async fn cancellable<T>(
    signal: Option<&AbortSignal>,
    future: impl Future<Output = Result<T, McpError>>,
) -> Result<T, McpError> {
    if signal.is_some_and(AbortSignal::is_aborted) {
        return Err(McpError::OAuth(OAuthError::Cancelled));
    }
    match signal {
        Some(signal) => {
            tokio::select! {
                result = future => result,
                () = signal.cancelled() => Err(McpError::OAuth(OAuthError::Cancelled)),
            }
        }
        None => future.await,
    }
}

/// The first value of `name` in `url`'s query string.
fn query_param(url: &Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .filter(|value| !value.is_empty())
}

/// `task`'s result, or [`OAuthError::Cancelled`] as soon as `signal` aborts. The task keeps running:
/// a refresh the server answered must save its tokens.
async fn until_aborted<T>(
    signal: Option<&AbortSignal>,
    task: tokio::task::JoinHandle<T>,
) -> Result<T, McpError> {
    let Some(signal) = signal else {
        return task
            .await
            .map_err(|error| McpError::transport(format!("OAuth task failed: {error}")));
    };
    tokio::select! {
        joined = task => joined
            .map_err(|error| McpError::transport(format!("OAuth task failed: {error}"))),
        () = signal.cancelled() => Err(McpError::OAuth(OAuthError::Cancelled)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_merge_in_order_without_duplicates() {
        assert_eq!(
            merge_scopes(&[Some("a b"), Some("b c")]).as_deref(),
            Some("a b c")
        );
        assert_eq!(merge_scopes(&[None, None]), None);
        assert_eq!(merge_scopes(&[Some("  "), Some("a")]).as_deref(), Some("a"));
    }

    #[tokio::test]
    async fn a_stored_client_that_cannot_use_the_redirect_uri_is_dropped_with_its_tokens() {
        use crate::oauth::flow::OAuthState;
        use crate::oauth::types::OAuthClientInformationFull;

        let options = McpSignInOptions {
            server_url: "https://mcp.example/mcp".into(),
            store: Arc::new(MemoryServerStore::default()),
            settings: McpOAuthSettings::default(),
            client_name: "dpi".into(),
            client_metadata_documents: None,
            redirect_url: "http://127.0.0.1:1234/callback".into(),
            challenge: None,
            signal: None,
            fetch: Arc::new(crate::http::NoFetch),
        };
        let stored = OAuthState {
            server_url: options.server_url.clone(),
            client_information: Some(OAuthClientInformationFull {
                client_id: "c1".into(),
                redirect_uris: vec!["http://127.0.0.1:9999/callback".into()],
                ..Default::default()
            }),
            tokens: Some(crate::oauth::types::OAuthTokens {
                access_token: "a".into(),
                token_type: "bearer".into(),
                expires_in: None,
                scope: None,
                refresh_token: Some("r".into()),
                id_token: None,
                extra: Default::default(),
            }),
            oauth_state: Some("old".into()),
            code_verifier: Some("verifier".into()),
            ..Default::default()
        };
        let next = state_for_sign_in(&stored, &options);
        assert_eq!(next.oauth_state, None);
        assert_eq!(next.client_information, None);
        assert_eq!(next.tokens, None);
        // The pending verifier belongs to the state that was just dropped.
        assert_eq!(next.code_verifier.as_deref(), Some("verifier"));
    }

    /// A store that keeps one state in memory, with the refresh lock always free.
    #[derive(Default)]
    struct MemoryServerStore {
        value: std::sync::Mutex<Option<crate::oauth::flow::OAuthState>>,
    }

    #[async_trait::async_trait]
    impl crate::oauth::provider::McpOAuthStateStore for MemoryServerStore {
        async fn load(&self) -> Result<Option<crate::oauth::flow::OAuthState>, McpError> {
            Ok(self.value.lock().expect("state").clone())
        }

        async fn save(&self, state: crate::oauth::flow::OAuthState) -> Result<(), McpError> {
            *self.value.lock().expect("state") = Some(state);
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl McpOAuthServerStore for MemoryServerStore {
        async fn with_refresh_lock(
            &self,
            work: Box<dyn FnOnce() -> crate::oauth::client_settings::RefreshWork + Send>,
        ) -> Result<(), McpError> {
            work().await
        }
    }
}
