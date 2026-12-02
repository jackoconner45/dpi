// Supplying bearer tokens to an MCP HTTP transport, from `auth-provider.ts`.
//
// The transport asks for a token before each request whose answer it waits for, and hands a 401 (or
// a 403 asking for more scope) back to the provider once, so the provider can refresh and let the
// request be retried. Everything about *how* a token is obtained - a loopback sign-in, a stored
// credential, a metadata document - is the provider's business, which is why this is a trait.

use std::sync::Arc;

use crate::error::McpError;
use crate::http::{HeaderMap, McpFetch};

/// What a rejected request tells its provider.
pub struct UnauthorizedContext {
    /// The 401 response, or a 403 response whose challenge reports `insufficient_scope`.
    pub status: u16,
    /// The rejected response's headers, for the `WWW-Authenticate` challenge.
    pub headers: HeaderMap,
    pub server_url: url::Url,
    /// The fetcher the transport uses, so a provider can perform its own token requests through it.
    pub fetch: Arc<dyn McpFetch>,
    /// The access token the rejected request carried, if any. A different current token means another
    /// request already refreshed it.
    pub token: Option<String>,
}

impl UnauthorizedContext {
    /// The `WWW-Authenticate` header value, which is where the OAuth parameters live.
    pub fn www_authenticate(&self) -> Option<&str> {
        self.headers.get("www-authenticate")
    }
}

/// Supplies bearer tokens to an MCP HTTP transport and may refresh them after a 401 response.
#[async_trait::async_trait]
pub trait AuthProvider: Send + Sync {
    /// The token for the next request. May refresh it over the network first, so the transport calls
    /// it only before requests whose answer it waits for. Closing a session reuses the token of the
    /// last request.
    async fn token(&self) -> Result<Option<String>, McpError>;

    /// Called once for a 401 (or a 403 that asks for more scope). Returning `Ok(())` lets the
    /// transport retry with whatever credentials the provider left behind; an error fails the
    /// request with that error, so a provider that needs a browser returns an error that says so.
    async fn on_unauthorized(&self, _context: UnauthorizedContext) -> Result<(), McpError> {
        Ok(())
    }
}

/// A provider that always reports the same token and never refreshes.
pub struct StaticToken(pub Option<String>);

#[async_trait::async_trait]
impl AuthProvider for StaticToken {
    async fn token(&self) -> Result<Option<String>, McpError> {
        Ok(self.0.clone())
    }
}
