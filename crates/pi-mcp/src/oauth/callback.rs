// The loopback callback server a browser is redirected to, from `oauth/callback.ts`.
//
// The server is the other half of the authorization request: it receives `?code=…&state=…`, checks
// that the `state` belongs to a wait this process started, and answers the browser with a page
// saying whether the sign-in worked. Requests for any other path are 404s, and a sign-in that pins a
// path (a server-specific redirect URI) rejects a response that arrives on a different one, so an
// authorization server cannot deliver a code for one MCP server to another (RFC 9700 section
// 4.4.2.2).
//
// ## Divergences
//
//   * **HTTP/1.1 is parsed by hand.** hyper/axum are not dependencies of this crate and one GET with
//     a query string is the whole protocol here. Only the request line and the headers up to the
//     blank line are read; a body is never expected and `Connection: close` ends every response.
//   * **The wait is a future, not a callback registry.** The original keeps `resolve`/`reject` in a
//     map and returns a `Promise`; here [`OAuthCallbackServer::wait_for_callback`] registers a
//     one-shot channel and awaits it with the timeout, which also removes the entry when it elapses.
//   * **`close` aborts the accept task instead of draining keep-alive sockets.** Node's `close()`
//     waits for every connection and needs `closeAllConnections()` to drop idle ones; every
//     connection here is closed after its response, so there is nothing to drain.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::error::McpError;

/// An authorization response: the code, the `state` it answers, and the issuer that sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthCallback {
    pub code: String,
    pub state: String,
    pub iss: Option<String>,
}

/// Outcome shown on the browser page after the redirect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OAuthCallbackPage {
    /// The sign-in completed.
    Ok,
    /// It failed, with the message and optional details.
    Error {
        /// The reason, shown as the page's heading.
        message: String,
        /// Details, shown below the heading.
        details: Option<String>,
    },
}

impl OAuthCallbackPage {
    /// Whether the page reports success, the original's `page.ok`.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok)
    }
}

/// How a page is rendered, `renderPage`.
pub type CallbackPageRenderer =
    Arc<dyn Fn(&OAuthCallbackPage) -> String + Send + Sync>;

/// [`OAuthCallbackServer::listen`] options.
#[derive(Clone)]
pub struct OAuthCallbackServerOptions {
    /// Address to listen on. Default: `127.0.0.1`.
    pub host: Option<String>,
    /// Host name in `redirect_url`, for example `localhost` for a client registered with it while
    /// listening on `127.0.0.1`. Default: `host`.
    pub redirect_host: Option<String>,
    pub port: Option<u16>,
    pub path: Option<String>,
    /// More paths that receive the callback, for example a server-specific path of a redirect URI.
    pub extra_paths: Vec<String>,
    /// How long a wait may last. Default: five minutes.
    pub timeout_ms: Option<u64>,
    /// Render the browser page as HTML. Default: a plain-text message.
    pub render_page: Option<CallbackPageRenderer>,
}

impl Default for OAuthCallbackServerOptions {
    fn default() -> Self {
        Self {
            host: None,
            redirect_host: None,
            port: None,
            path: None,
            extra_paths: Vec::new(),
            timeout_ms: None,
            render_page: None,
        }
    }
}

/// The default page body, `plainText`.
fn plain_text(page: &OAuthCallbackPage) -> String {
    match page {
        OAuthCallbackPage::Ok => "Authorization complete. You may close this window.".to_string(),
        OAuthCallbackPage::Error { message, details } => match details {
            Some(details) => format!("{message}\n\n{details}"),
            None => message.clone(),
        },
    }
}

/// A pending wait on one `state`.
struct Pending {
    sender: oneshot::Sender<Result<OAuthCallback, String>>,
    path: Option<String>,
}

/// The loopback server that receives the authorization response.
pub struct OAuthCallbackServer {
    redirect_url: String,
    paths: Vec<String>,
    timeout_ms: u64,
    pending: Arc<Mutex<HashMap<String, Pending>>>,
    shutdown: Arc<tokio::sync::Notify>,
    accept_task: JoinHandle<()>,
}

impl OAuthCallbackServer {
    /// Bind and start accepting.
    ///
    /// # Errors
    ///
    /// Returns [`McpError::Io`] when the address cannot be bound, and a transport error when the
    /// listener is not a TCP socket.
    pub async fn listen(options: OAuthCallbackServerOptions) -> Result<Self, McpError> {
        let host = options.host.unwrap_or_else(|| "127.0.0.1".to_string());
        let redirect_host = options.redirect_host.unwrap_or_else(|| host.clone());
        let path = options.path.unwrap_or_else(|| "/callback".to_string());
        let listener = TcpListener::bind((host.as_str(), options.port.unwrap_or(0))).await?;
        let address = listener
            .local_addr()
            .map_err(|error| McpError::transport(format!("OAuth callback server did not bind to TCP: {error}")))?;
        let mut paths = vec![path.clone()];
        paths.extend(options.extra_paths.iter().cloned());
        let pending: Arc<Mutex<HashMap<String, Pending>>> = Arc::new(Mutex::new(HashMap::new()));
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let accept_task = {
            let pending = Arc::clone(&pending);
            let shutdown = Arc::clone(&shutdown);
            let render_page = options.render_page.clone();
            let paths = paths.clone();
            tokio::spawn(async move {
                loop {
                    let accepted = tokio::select! {
                        () = shutdown.notified() => break,
                        accepted = listener.accept() => accepted,
                    };
                    match accepted {
                        Ok((stream, _)) => {
                            let pending = Arc::clone(&pending);
                            let render_page = render_page.clone();
                            let paths = paths.clone();
                            tokio::spawn(async move {
                                handle_connection(stream, &paths, &pending, render_page.as_ref())
                                    .await;
                            });
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Ok(Self {
            redirect_url: format!(
                "http://{}:{}{path}",
                if redirect_host.contains(':') {
                    format!("[{redirect_host}]")
                } else {
                    redirect_host
                },
                address.port()
            ),
            paths,
            timeout_ms: options.timeout_ms.unwrap_or(5 * 60_000),
            pending,
            shutdown,
            accept_task,
        })
    }

    /// The redirect URI the server serves, with the port it bound.
    #[must_use]
    pub fn redirect_url(&self) -> &str {
        &self.redirect_url
    }

    /// The paths that receive the callback.
    #[must_use]
    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    /// Wait for the authorization response with `state`. With `path`, a response on another path
    /// fails, so a server-specific redirect URI can tell authorization servers apart (RFC 9700
    /// section 4.4.2.2).
    ///
    /// # Errors
    ///
    /// A transport error with the original's message: the `state` is already pending, the timeout
    /// elapsed, the server closed, the response arrived on another path, the server answered with
    /// an `error`, or the response carried no code.
    pub async fn wait_for_callback(
        &self,
        state: &str,
        path: Option<&str>,
    ) -> Result<OAuthCallback, McpError> {
        let (sender, receiver) = oneshot::channel();
        {
            let mut pending = self.pending.lock().expect("pending");
            if pending.contains_key(state) {
                return Err(McpError::transport("OAuth state is already pending"));
            }
            pending.insert(
                state.to_string(),
                Pending {
                    sender,
                    path: path.map(str::to_string),
                },
            );
        }
        match tokio::time::timeout(
            std::time::Duration::from_millis(self.timeout_ms),
            receiver,
        )
        .await
        {
            Ok(Ok(Ok(callback))) => Ok(callback),
            Ok(Ok(Err(message))) => Err(McpError::transport(message)),
            // The sender was dropped without an answer, which only `close` does.
            Ok(Err(_)) => Err(McpError::transport("OAuth callback server closed")),
            Err(_) => {
                self.pending.lock().expect("pending").remove(state);
                Err(McpError::transport("OAuth callback timed out"))
            }
        }
    }

    /// Reject every pending wait and stop accepting.
    pub fn close(&self) {
        let drained: Vec<(String, Pending)> = self
            .pending
            .lock()
            .expect("pending")
            .drain()
            .collect();
        for (_, pending) in drained {
            let _ = pending
                .sender
                .send(Err("OAuth callback server closed".to_string()));
        }
        self.shutdown.notify_waiters();
        self.accept_task.abort();
    }

}

impl Drop for OAuthCallbackServer {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

/// Serialise one page as an HTTP/1.1 response.
fn write_page(
    response: &mut Vec<u8>,
    status: u16,
    page: &OAuthCallbackPage,
    render_page: Option<&CallbackPageRenderer>,
) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Internal Server Error",
    };
    let (content_type, body) = match render_page {
        Some(render) => ("text/html; charset=utf-8", render(page)),
        None => ("text/plain; charset=utf-8", plain_text(page)),
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: {content_type}\r\ncache-control: no-store\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    response.extend_from_slice(head.as_bytes());
    response.extend_from_slice(body.as_bytes());
}

/// Read one request, answer it, and close.
async fn handle_connection(
    mut stream: TcpStream,
    paths: &[String],
    pending: &Arc<Mutex<HashMap<String, Pending>>>,
    render_page: Option<&CallbackPageRenderer>,
) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    // A request head is a few hundred bytes; anything beyond this is not a callback.
    while buffer.len() < 16 * 1024 {
        match stream.read(&mut chunk).await {
            Ok(0) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let head = String::from_utf8_lossy(&buffer);
    let target = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    let mut response = Vec::new();
    if paths
        .iter()
        .any(|path| path == target.split('?').next().unwrap_or(target))
    {
        settle(target, pending, render_page, &mut response);
    } else {
        write_page(
            &mut response,
            404,
            &OAuthCallbackPage::Error {
                message: "Not found".into(),
                details: None,
            },
            render_page,
        );
    }
    let _ = stream.write_all(&response).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

/// Decode and settle one callback request, writing the page into `response`.
fn settle(
    target: &str,
    pending: &Arc<Mutex<HashMap<String, Pending>>>,
    render_page: Option<&CallbackPageRenderer>,
    response: &mut Vec<u8>,
) -> Option<(String, Result<OAuthCallback, String>)> {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target, ""),
    };
    let param = |name: &str| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .filter(|value| !value.is_empty())
    };
    let Some(state) = param("state") else {
        write_page(
            response,
            400,
            &OAuthCallbackPage::Error {
                message: "Invalid or expired OAuth state".into(),
                details: None,
            },
            render_page,
        );
        return None;
    };
    let pending_entry = pending.lock().expect("pending").remove(&state);
    let Some(pending_entry) = pending_entry else {
        write_page(
            response,
            400,
            &OAuthCallbackPage::Error {
                message: "Invalid or expired OAuth state".into(),
                details: None,
            },
            render_page,
        );
        return None;
    };
    let (result, status, page) = if pending_entry
        .path
        .as_deref()
        .is_some_and(|pinned| pinned != path)
    {
        (
            Err("The authorization response arrived on another redirect URI".to_string()),
            400,
            OAuthCallbackPage::Error {
                message: "Unexpected redirect URI".into(),
                details: None,
            },
        )
    } else if let Some(error) = param("error") {
        let description = param("error_description").unwrap_or(error);
        (
            Err(description.clone()),
            200,
            OAuthCallbackPage::Error {
                message: "Authorization failed. You may close this window.".into(),
                details: Some(description),
            },
        )
    } else if let Some(code) = param("code") {
        (
            Ok(OAuthCallback {
                code,
                state: state.clone(),
                iss: param("iss"),
            }),
            200,
            OAuthCallbackPage::Ok,
        )
    } else {
        (
            Err("OAuth callback did not include an authorization code".to_string()),
            400,
            OAuthCallbackPage::Error {
                message: "Missing authorization code".into(),
                details: None,
            },
        )
    };
    write_page(response, status, &page, render_page);
    let _ = pending_entry.sender.send(result.clone());
    Some((state, result))
}

impl std::fmt::Debug for OAuthCallbackServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OAuthCallbackServer")
            .field("redirect_url", &self.redirect_url)
            .field("paths", &self.paths)
            .field("timeout_ms", &self.timeout_ms)
            .finish_non_exhaustive()
    }
}
