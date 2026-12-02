// How the authorization response of a sign-in reaches a local application, from `oauth/loopback.ts`.
//
// Two ways, whichever comes first: the browser redirects to a loopback callback server, or the user
// pastes the redirect URL from the browser address bar (over SSH, or when a firewall blocks the
// callback). `wait_for_loopback_sign_in` races them, and `response_from_redirect_url` performs the
// same checks on a pasted URL that the callback server performs on a request.
//
// ## Divergences
//
//   * **The paste prompt is a factory, not an `AbortSignal` consumer.** The original hands the
//     prompt a signal that is aborted when the callback arrives. Here the prompt's future is simply
//     dropped when the other side of the race wins, which is what an abort does to a terminal read.
//   * **A lost race leaves its pending callback entry until `close`.** Dropping an `async fn` future
//     is the only way to stop it, and the entry it registered is drained by
//     [`OAuthCallbackServer::close`], which the caller runs when the sign-in ends.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use url::Url;

use crate::abort::AbortSignal;
use crate::error::{McpError, OAuthError};
use crate::oauth::callback::{
    CallbackPageRenderer, OAuthCallbackServer, OAuthCallbackServerOptions,
};
use crate::oauth::client_settings::{
    McpClientMetadataDocuments, McpOAuthServerStore, McpOAuthSettings,
    offers_client_metadata_document, server_specific_path,
};
use crate::oauth::sign_in::{McpAuthorizationResponse, McpSignInRedirect, cancellable};

/// Asks for the redirect URL from the browser address bar. `None` (or an empty string) cancels the
/// sign-in.
pub type RedirectUrlPrompt =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<String>> + Send>> + Send + Sync>;

/// A loopback callback server and the redirect URI it serves.
pub struct McpLoopbackCallback {
    pub callback: OAuthCallbackServer,
    /// Pass to `start_mcp_sign_in` and `complete_mcp_sign_in`.
    pub redirect_url: String,
}

/// What [`listen_for_loopback_sign_in`] needs.
pub struct LoopbackSignInOptions {
    pub server_url: String,
    pub store: Arc<dyn McpOAuthServerStore>,
    pub settings: McpOAuthSettings,
    pub client_metadata_documents: Option<McpClientMetadataDocuments>,
    /// Renders the browser page after the redirect. Default: plain text.
    pub render_page: Option<CallbackPageRenderer>,
}

/// Listen for the authorization response of a sign-in on loopback, where `settings` say:
/// `callbackUrl` and `callbackPort`, else the port of the stored client's redirect URI (so that
/// client stays valid) or a free one. `client_metadata_documents` makes the callback server also
/// serve the server-specific redirect URI. Close the callback server when the sign-in ends.
///
/// # Errors
///
/// [`McpError::Io`] when the configured host and port cannot be bound, and a transport error when
/// `callbackUrl` is not a URL.
pub async fn listen_for_loopback_sign_in(
    options: LoopbackSignInOptions,
) -> Result<McpLoopbackCallback, McpError> {
    let loopback = crate::oauth::client_settings::loopback_settings(&options.settings)?;
    let registered = options
        .store
        .load()
        .await?
        .and_then(|state| state.client_information)
        .and_then(|client| client.redirect_uris.into_iter().next());
    let port = loopback.port.or_else(|| {
        registered
            .as_deref()
            .and_then(|url| Url::parse(url).ok())
            .and_then(|url| url.port())
    });
    let offers_document = offers_client_metadata_document(
        &options.settings,
        options.client_metadata_documents.as_ref(),
        &loopback.url,
    );
    let extra_paths = if offers_document {
        // The redirect URI of a server-specific Client ID Metadata Document.
        vec![server_specific_path(&loopback.path, &options.server_url)]
    } else {
        Vec::new()
    };
    let listen_options = OAuthCallbackServerOptions {
        host: Some(loopback.host.clone()),
        redirect_host: Some(loopback.redirect_host.clone()),
        port: None,
        path: Some(loopback.path.clone()),
        extra_paths,
        timeout_ms: None,
        render_page: options.render_page,
    };
    let callback = match OAuthCallbackServer::listen(OAuthCallbackServerOptions {
        port: Some(port.unwrap_or(0)),
        ..listen_options.clone()
    })
    .await
    {
        Ok(callback) => callback,
        Err(error) => {
            // A configured port is required; the stored client's port is only preferred.
            if loopback.port.is_some() || port.is_none() {
                return Err(error);
            }
            OAuthCallbackServer::listen(listen_options).await?
        }
    };
    let redirect_url = loopback
        .fixed_redirect_url
        .clone()
        .unwrap_or_else(|| callback.redirect_url().to_string());
    Ok(McpLoopbackCallback {
        callback,
        redirect_url,
    })
}

/// What [`wait_for_loopback_sign_in`] needs.
pub struct LoopbackWaitOptions<'a> {
    pub callback: &'a OAuthCallbackServer,
    /// The `Redirect` result of `start_mcp_sign_in`.
    pub authorization: &'a McpSignInRedirect,
    /// Ask for the redirect URL, for when the browser cannot reach the loopback callback (for
    /// example over SSH). Dropped once the callback arrives or the sign-in is cancelled. Resolving
    /// to `None` or an empty string cancels the sign-in.
    pub prompt_for_redirect_url: Option<RedirectUrlPrompt>,
    pub signal: Option<AbortSignal>,
}

/// Wait for the authorization response on a loopback callback server, or for a redirect URL the user
/// pastes from the browser address bar, whichever comes first. Aborting `signal` stops the wait with
/// [`OAuthError::Cancelled`].
///
/// # Errors
///
/// [`OAuthError::Cancelled`] when the sign-in is cancelled, and the callback server's or the pasted
/// URL's message otherwise.
pub async fn wait_for_loopback_sign_in(
    options: LoopbackWaitOptions<'_>,
) -> Result<McpAuthorizationResponse, McpError> {
    let authorization = options.authorization;
    let path = Url::parse(&authorization.redirect_url)
        .map(|url| url.path().to_string())
        .unwrap_or_else(|_| "/callback".to_string());
    let browser = options
        .callback
        .wait_for_callback(&authorization.state, Some(&path));
    let prompt = async {
        match &options.prompt_for_redirect_url {
            Some(prompt) => match (prompt)().await {
                Some(input) if !input.trim().is_empty() => {
                    response_from_redirect_url(&input, authorization)
                }
                _ => Err(McpError::OAuth(OAuthError::Cancelled)),
            },
            None => std::future::pending::<Result<McpAuthorizationResponse, McpError>>().await,
        }
    };
    cancellable(options.signal.as_ref(), async move {
        tokio::select! {
            result = browser => result,
            result = prompt => result,
        }
    })
    .await
}

/// The authorization response in a redirect URL the user pasted from the browser address bar. Fails
/// when the URL is not on the sign-in's redirect URI, carries another `state`, or reports an error.
///
/// # Errors
///
/// The messages above, each as a transport error so the sign-in's report carries it verbatim.
pub fn response_from_redirect_url(
    input: &str,
    authorization: &McpSignInRedirect,
) -> Result<McpAuthorizationResponse, McpError> {
    let url = Url::parse(input.trim()).map_err(|_| {
        McpError::transport("Expected the full redirect URL from the browser address bar")
    })?;
    let redirect_url = Url::parse(&authorization.redirect_url)
        .map_err(|_| McpError::transport("invalid OAuth redirect URL"))?;
    // A server-specific redirect URI tells authorization servers apart, so it must match exactly.
    if url.origin() != redirect_url.origin() || url.path() != redirect_url.path() {
        return Err(McpError::transport(
            "The redirect URL does not match this sign-in's redirect URI",
        ));
    }
    let param = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    if let Some(error) = param("error") {
        return Err(McpError::transport(
            param("error_description").unwrap_or(error),
        ));
    }
    if param("state").as_deref() != Some(authorization.state.as_str()) {
        return Err(McpError::transport(
            "The redirect URL belongs to a different sign-in",
        ));
    }
    let Some(code) = param("code") else {
        return Err(McpError::transport(
            "The redirect URL does not contain an authorization code",
        ));
    };
    Ok(McpAuthorizationResponse {
        code,
        state: authorization.state.clone(),
        iss: param("iss"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authorization(redirect_url: &str) -> McpSignInRedirect {
        McpSignInRedirect {
            authorization_url: "https://auth.example/authorize".into(),
            redirect_url: redirect_url.into(),
            state: "state-1".into(),
            scope: None,
        }
    }

    #[test]
    fn a_pasted_redirect_url_is_checked_against_the_sign_in() {
        let sign_in = authorization("http://127.0.0.1:4321/callback");
        let response = response_from_redirect_url(
            "http://127.0.0.1:4321/callback?code=abc&state=state-1&iss=https%3A%2F%2Fauth.example",
            &sign_in,
        )
        .expect("a matching redirect");
        assert_eq!(response.code, "abc");
        assert_eq!(response.iss.as_deref(), Some("https://auth.example"));
        assert_eq!(
            response_from_redirect_url(
                "http://127.0.0.1:4321/other?code=a&state=state-1",
                &sign_in
            )
            .expect_err("wrong path")
            .to_string(),
            "The redirect URL does not match this sign-in's redirect URI"
        );
        assert_eq!(
            response_from_redirect_url("http://127.0.0.1:4321/callback?code=a&state=no", &sign_in)
                .expect_err("wrong state")
                .to_string(),
            "The redirect URL belongs to a different sign-in"
        );
        assert_eq!(
            response_from_redirect_url(
                "http://127.0.0.1:4321/callback?error=access_denied&state=state-1",
                &sign_in
            )
            .expect_err("error")
            .to_string(),
            "access_denied"
        );
        assert_eq!(
            response_from_redirect_url("not a url", &sign_in)
                .expect_err("not a url")
                .to_string(),
            "Expected the full redirect URL from the browser address bar"
        );
    }
}
