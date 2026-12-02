// The loopback OAuth redirect handler: `packages/ai/src/auth/oauth/callback-server.ts`.
//
// A browser sign-in ends by redirecting to a URL this process serves. The original builds that with
// `node:http`, binds a loopback port (falling back to an ephemeral one when the preferred port is
// taken), accepts one callback, and answers with the page from `oauth-page.ts`. The rules the port
// keeps, in the order the original applies them:
//
//   1. Not a `GET` on the configured path: 404 `Callback route not found.`, and the flow keeps
//      waiting.
//   2. A `state` was expected and does not match: 400 `State mismatch.`, keep waiting.
//   3. A callback was already claimed or the wait already settled: 409 `This sign-in has already been
//      handled.` - only the first callback completes, even while its completion is in flight.
//   4. The provider redirected with `error`: 400, and the wait rejects with
//      `<provider> authorization failed: <description>`, where the description falls back to the
//      error code.
//   5. No `code`: 400 `Missing authorization code.`, keep waiting.
//   6. Otherwise the code is claimed and `complete(code)` runs **before** the page is sent, so the
//      page can report an exchange failure: 200 `Signed in to <provider>. You may now close this
//      page.`, or 502 `<provider> sign-in failed.` with the failure's message.
//
// Deviations, each at its point below:
//
//   * The server is tokio, not `node:http`. The response is written by hand with the three headers
//     the flow sets (`content-type`, `cache-control`, `content-length`); the original's response also
//     carries Node's `Date`/`Connection`, which no port can reproduce byte for byte and which the
//     oracle therefore strips.
//   * `waitForCallbackOrManualInput` races two promises in the original and cannot abort a prompt
//     through `AuthInteraction`; the port races the two futures and drops the loser, which is what
//     the prompt's `signal` was for.
//   * `AbortSignal` is the context's [`CancelToken`], which is a flag with no notification, so a
//     pending wait checks it every [`CANCEL_POLL_MS`].

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dpi_ai_core::CancelToken;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use crate::auth::{AuthInteraction, AuthPrompt, ModelsError};
use crate::oauth::oauth_page::{oauth_error_html, oauth_success_html};
use crate::oauth::runtime::{LOGIN_CANCELLED, oauth_error};
use crate::oauth::trusted_url::{parse_pasted, query_param};

/// A completion future, `complete`'s return in the original.
pub type CallbackCompletion<T> =
    Pin<Box<dyn Future<Output = Result<T, ModelsError>> + Send + 'static>>;

/// `OAuthCallbackServerOptions`: what the flow configures before the browser opens.
pub struct OAuthCallbackServerOptions<T> {
    /// Provider name used on the browser page, for example `OpenAI`.
    pub provider_name: String,
    /// Address to listen on.
    pub host: String,
    /// Port to listen on; `0` picks a free port.
    pub port: u16,
    /// The callback path, e.g. `/callback`.
    pub path: String,
    /// Host in `redirect_uri` when it differs from `host`, for example `localhost`.
    pub redirect_host: Option<String>,
    /// Expected `state` parameter. Omit when the provider does not send one.
    pub state: Option<String>,
    /// Finishes the sign-in with the received code before the page is sent.
    pub complete: Arc<dyn Fn(String) -> CallbackCompletion<T> + Send + Sync>,
    /// How long to wait for the browser.
    pub timeout_ms: Option<u64>,
}

/// Why the server could not bind. The flows treat the two cases differently.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallbackServerStartError {
    /// The requested port is already held, `EADDRINUSE`.
    AddressInUse,
    /// Any other bind failure, carrying the original's message.
    Failed(String),
}

impl std::fmt::Display for CallbackServerStartError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AddressInUse => formatter.write_str("address already in use"),
            Self::Failed(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for CallbackServerStartError {}

/// How long a pending wait waits before re-checking the cancellation flag.
const CANCEL_POLL_MS: u64 = 25;

/// A started callback server, `OAuthCallbackServer<T>`.
pub struct OAuthCallbackServer<T> {
    state: Arc<ServerState<T>>,
    timeout_ms: Option<u64>,
}

struct ServerState<T> {
    provider_name: String,
    path: String,
    expected_state: Option<String>,
    complete: Arc<dyn Fn(String) -> CallbackCompletion<T> + Send + Sync>,
    claimed: AtomicBool,
    settled: AtomicBool,
    outcome: Mutex<Option<Result<Option<T>, ModelsError>>>,
    settled_notify: Notify,
    shutdown: Notify,
    /// Set when the wait is decided: a `Notify` only wakes a waiter that is already parked, so the
    /// accept loop checks this before waiting again.
    shutting_down: AtomicBool,
    redirect_uri: String,
}

impl<T: Clone + Send + 'static> ServerState<T> {
    fn finish(&self, result: Result<Option<T>, ModelsError>) {
        if self.settled.swap(true, Ordering::SeqCst) {
            return;
        }
        *self.outcome.lock().expect("not poisoned") = Some(result);
        // Settling the wait does not stop the listener: the original keeps accepting until
        // `close()`, which is what makes a late request answer 409 instead of being refused.
        self.settled_notify.notify_waiters();
    }

    fn outcome(&self) -> Option<Result<Option<T>, ModelsError>> {
        self.outcome.lock().expect("not poisoned").clone()
    }
}

impl<T: Clone + Send + 'static> OAuthCallbackServer<T> {
    /// `redirectUri`: the URL the provider must redirect to.
    ///
    /// The host is the configured `redirect_host` (or the bind host), bracketed when it is an IPv6
    /// literal, and the port is the one the listener actually bound - which is why the URL is only
    /// known after `start`.
    #[must_use]
    pub fn redirect_uri(&self) -> String {
        self.state.redirect_uri.clone()
    }

    /// Resolves with the result of `complete`, or `None` after [`Self::cancel`].
    ///
    /// # Errors
    ///
    /// Returns when the provider redirects with an error, `complete` fails, the context is
    /// cancelled, the timeout elapses, or the server is closed.
    pub async fn wait(&self, cancel: Option<&CancelToken>) -> Result<Option<T>, ModelsError> {
        let timeout = self.timeout_ms.map(Duration::from_millis);
        match timeout {
            Some(timeout) => {
                let provider = self.state.provider_name.clone();
                tokio::time::timeout(timeout, self.wait_loop(cancel))
                    .await
                    .unwrap_or_else(|_| {
                        self.state
                            .finish(Err(oauth_error(format!("{provider} sign-in timed out"))));
                        self.state.outcome().expect("just settled")
                    })
            }
            None => self.wait_loop(cancel).await,
        }
    }

    async fn wait_loop(&self, cancel: Option<&CancelToken>) -> Result<Option<T>, ModelsError> {
        loop {
            if let Some(outcome) = self.state.outcome() {
                return outcome;
            }
            if cancel.is_some_and(CancelToken::is_cancelled) {
                self.state.finish(Err(oauth_error(LOGIN_CANCELLED)));
                continue;
            }
            tokio::select! {
                () = self.state.settled_notify.notified() => {}
                () = tokio::time::sleep(Duration::from_millis(CANCEL_POLL_MS)) => {}
            }
        }
    }

    /// Stops waiting for the browser unless a callback is already being completed.
    pub fn cancel(&self) {
        if !self.state.claimed.load(Ordering::SeqCst) {
            self.state.finish(Ok(None));
        }
    }

    /// Stops accepting callbacks, and fails a pending wait with `OAuth callback server closed`.
    pub fn close(&self) {
        self.state
            .finish(Err(oauth_error("OAuth callback server closed")));
        self.state.shutting_down.store(true, Ordering::SeqCst);
        self.state.shutdown.notify_waiters();
    }
}

/// `startOAuthCallbackServer`: bind the loopback listener and start accepting one callback.
///
/// # Errors
///
/// Returns [`CallbackServerStartError::AddressInUse`] when the port is held, `Failed` for any other
/// bind failure, and `Failed("Login cancelled")` when the context is already cancelled.
pub async fn start_oauth_callback_server<T: Clone + Send + 'static>(
    options: OAuthCallbackServerOptions<T>,
    context: &crate::oauth::runtime::OAuthContext,
) -> Result<OAuthCallbackServer<T>, CallbackServerStartError> {
    if context.is_cancelled() {
        return Err(CallbackServerStartError::Failed(
            LOGIN_CANCELLED.to_string(),
        ));
    }
    let listener = TcpListener::bind((options.host.as_str(), options.port))
        .await
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AddrInUse {
                CallbackServerStartError::AddressInUse
            } else {
                CallbackServerStartError::Failed(error.to_string())
            }
        })?;
    let port = listener
        .local_addr()
        .map_err(|error| CallbackServerStartError::Failed(error.to_string()))?
        .port();
    let redirect_host = options
        .redirect_host
        .unwrap_or_else(|| options.host.clone());
    let authority = if redirect_host.contains(':') {
        format!("[{redirect_host}]:{port}")
    } else {
        format!("{redirect_host}:{port}")
    };
    let state = Arc::new(ServerState {
        provider_name: options.provider_name,
        path: options.path.clone(),
        expected_state: options.state,
        complete: options.complete,
        claimed: AtomicBool::new(false),
        settled: AtomicBool::new(false),
        outcome: Mutex::new(None),
        settled_notify: Notify::new(),
        shutdown: Notify::new(),
        shutting_down: AtomicBool::new(false),
        redirect_uri: format!("http://{authority}{}", options.path),
    });
    let accept_state = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            if accept_state.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        let connection_state = Arc::clone(&accept_state);
                        tokio::spawn(async move {
                            handle_connection(connection_state, stream).await;
                        });
                    }
                    // A failed accept settles the wait, as the server's `error` listener does.
                    Err(error) => {
                        accept_state.finish(Err(oauth_error(error.to_string())));
                        return;
                    }
                },
                () = accept_state.shutdown.notified() => return,
            }
        }
    });
    Ok(OAuthCallbackServer {
        state,
        timeout_ms: options.timeout_ms,
    })
}

/// One accepted connection: read the request line, apply the rules, answer, and settle the wait.
async fn handle_connection<T: Clone + Send + 'static>(
    state: Arc<ServerState<T>>,
    mut stream: TcpStream,
) {
    let Some((method, target)) = read_request(&mut stream).await else {
        return;
    };
    // `new URL(request.url ?? "/", "http://localhost")`: only the path and query matter.
    let parsed = url::Url::parse(&format!("http://localhost{target}")).ok();
    let path = parsed.as_ref().map_or("/", url::Url::path);
    let param = |name: &str| parsed.as_ref().and_then(|url| query_param(url, name));

    if method != "GET" || path != state.path {
        send_page(
            &mut stream,
            404,
            &oauth_error_html("Callback route not found.", None),
        )
        .await;
        return;
    }
    if let Some(expected) = state.expected_state.as_deref()
        && param("state").as_deref() != Some(expected)
    {
        send_page(&mut stream, 400, &oauth_error_html("State mismatch.", None)).await;
        return;
    }
    if state.claimed.load(Ordering::SeqCst) || state.settled.load(Ordering::SeqCst) {
        send_page(
            &mut stream,
            409,
            &oauth_error_html("This sign-in has already been handled.", None),
        )
        .await;
        return;
    }
    if let Some(error) = param("error") {
        let description = param("error_description").unwrap_or_else(|| error.clone());
        let page = oauth_error_html(
            &format!("{} authorization failed.", state.provider_name),
            Some(&description),
        );
        send_page(&mut stream, 400, &page).await;
        state.finish(Err(oauth_error(format!(
            "{} authorization failed: {description}",
            state.provider_name
        ))));
        return;
    }
    let Some(code) = param("code") else {
        send_page(
            &mut stream,
            400,
            &oauth_error_html("Missing authorization code.", None),
        )
        .await;
        return;
    };
    state.claimed.store(true, Ordering::SeqCst);
    let completion = (state.complete)(code);
    match completion.await {
        Ok(value) => {
            let page = oauth_success_html(&format!(
                "Signed in to {}. You may now close this page.",
                state.provider_name
            ));
            send_page(&mut stream, 200, &page).await;
            state.finish(Ok(Some(value)));
        }
        Err(error) => {
            let page = oauth_error_html(
                &format!("{} sign-in failed.", state.provider_name),
                Some(&error.message),
            );
            send_page(&mut stream, 502, &page).await;
            state.finish(Err(error));
        }
    }
}

/// The HTTP status reason phrase for the five statuses the flow sends.
fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        502 => "Bad Gateway",
        _ => "Unknown",
    }
}

/// `sendPage`: the status line, the flow's two headers, the length, and the body.
async fn send_page(stream: &mut TcpStream, status: u16, html: &str) {
    let response = format!(
        "HTTP/1.1 {status} {}\r\ncontent-type: text/html; charset=utf-8\r\ncache-control: no-store\r\ncontent-length: {}\r\n\r\n{html}",
        status_reason(status),
        html.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

/// The request line of an HTTP/1.1 request: the method and the path-with-query.
async fn read_request(stream: &mut TcpStream) -> Option<(String, String)> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if buffer.len() > 16 * 1024 {
            return None;
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let head = String::from_utf8_lossy(&buffer);
    let line = head.lines().next()?;
    let mut parts = line.split(' ');
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    Some((method, target))
}

/// The callback the wait settled on, `waitForCallbackOrManualInput`'s result.
#[derive(Clone, Debug, PartialEq)]
pub enum CallbackOrManual<T> {
    /// The browser reached the loopback server.
    Callback(T),
    /// The user pasted a code or redirect URL.
    Manual(String),
}

/// Wait for the browser callback, or for the user to paste the code or redirect URL.
///
/// Without a callback server only the manual prompt is used.
///
/// # Errors
///
/// Returns the callback's failure, or the prompt's failure when the prompt is what settled first.
pub async fn wait_for_callback_or_manual_input<T: Clone + Send + 'static>(
    interaction: &dyn AuthInteraction,
    callback: Option<&OAuthCallbackServer<T>>,
    message: &str,
    placeholder: String,
    cancel: Option<&CancelToken>,
) -> Result<CallbackOrManual<T>, ModelsError> {
    let prompt = AuthPrompt::ManualCode {
        message: message.to_string(),
        placeholder: Some(placeholder),
    };
    let Some(callback) = callback else {
        let input = interaction.prompt(&prompt).await?;
        return Ok(CallbackOrManual::Manual(input));
    };
    let manual = interaction.prompt(&prompt);
    tokio::pin!(manual);
    tokio::select! {
        waited = callback.wait(cancel) => match waited? {
            Some(value) => Ok(CallbackOrManual::Callback(value)),
            // Cancelled or closed without a value: the pasted input is what is left.
            None => manual.await.map(CallbackOrManual::Manual),
        },
        input = &mut manual => {
            callback.cancel();
            input.map(CallbackOrManual::Manual)
        }
    }
}

/// `parseAuthorizationInput` for the two flows that accept a pasted code or redirect URL.
///
/// The original tries `new URL(value)` first, then a `code#state` pair, then a query string, and
/// otherwise treats the whole input as the code.
#[must_use]
pub fn parse_authorization_input(input: &str) -> (Option<String>, Option<String>) {
    let value = crate::js::trim(input);
    if value.is_empty() {
        return (None, None);
    }
    if let Some(url) = parse_pasted(value) {
        return (query_param(&url, "code"), query_param(&url, "state"));
    }
    if let Some((code, state)) = value.split_once('#') {
        return (Some(code.to_string()), Some(state.to_string()));
    }
    if value.contains("code=") {
        let mut code = None;
        let mut state = None;
        for (name, value) in url::form_urlencoded::parse(value.as_bytes()) {
            match name.as_ref() {
                "code" if code.is_none() => code = Some(value.into_owned()),
                "state" if state.is_none() => state = Some(value.into_owned()),
                _ => {}
            }
        }
        return (code, state);
    }
    (Some(value.to_string()), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pasted_redirect_url_yields_its_code_and_state() {
        let (code, state) =
            parse_authorization_input("  http://localhost:53692/callback?code=abc&state=xyz ");
        assert_eq!(code.as_deref(), Some("abc"));
        assert_eq!(state.as_deref(), Some("xyz"));
    }

    #[test]
    fn the_copied_code_form_and_a_bare_code_are_both_read() {
        assert_eq!(
            parse_authorization_input("the-code#the-state"),
            (Some("the-code".to_string()), Some("the-state".to_string()))
        );
        assert_eq!(
            parse_authorization_input("code=the-code&state=the-state"),
            (Some("the-code".to_string()), Some("the-state".to_string()))
        );
        assert_eq!(
            parse_authorization_input(" the-code "),
            (Some("the-code".to_string()), None)
        );
        assert_eq!(parse_authorization_input("   "), (None, None));
    }
}
