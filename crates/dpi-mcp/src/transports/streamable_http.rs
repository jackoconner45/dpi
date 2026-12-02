// The Streamable HTTP transport, from `transports/streamable-http.ts`.
//
// Every JSON-RPC message is one HTTP POST. A request may be answered inline as `application/json`
// or as a `text/event-stream` whose events carry the reply (and any notifications the server sends
// meanwhile); a notification or response is answered `202` with no body. The server may assign a
// session id (`Mcp-Session-Id`), which every later request must echo, and may offer a long-lived GET
// stream for server-initiated messages.
//
// Three behaviours are worth stating because they are where a reimplementation usually diverges:
//
//   * The `Accept` header lists *both* `application/json` and `text/event-stream`, in that order. A
//     server may insist on it.
//   * A response stream that ends before the reply arrives is resumed with `GET` and
//     `Last-Event-ID`, if the server assigned ids. Only when that fails does the request fail, as a
//     synthetic `internalError` response for the request's id - which is what makes the client's
//     pending request reject instead of hanging.
//   * A 401 (or a 403 whose challenge says `insufficient_scope`) is handed to the auth provider
//     once, and the request is retried with whatever token the provider left behind.
//
// `fetch` is a trait here (see `http.rs`), so the transport is testable against a scripted server
// with no sockets and no TLS. The state a background task needs lives in `Core`, which the task owns
// (`Arc<Core>`) after `send` has returned.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::abort::{AbortController, AbortSignal};
use crate::auth::{AuthProvider, UnauthorizedContext};
use crate::error::McpError;
use crate::http::{BodyStream, HeaderMap, McpFetch, McpHttpRequest, McpHttpResponse};
use crate::protocol::jsonrpc::{
    JsonRpcErrorObject, JsonRpcErrorResponse, JsonRpcId, JsonRpcMessage, JsonRpcRequest,
    JsonRpcResponse, codes, normalize_own_request_id, parse_json_rpc_message, parse_json_rpc_text,
};
use crate::transports::sse::{ConsumeSseOptions, SseEvent, consume_sse_stream};
use crate::transports::transport::{
    DEFAULT_MAX_MESSAGE_BYTES, ListenerGuard, McpTransport, McpTransportSendOptions,
    TransportCloseListener, TransportErrorListener, TransportEvents, TransportMessageListener,
};

const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const ERROR_MESSAGE_BODY_CHARS: usize = 500;
const DEFAULT_RECONNECT_INITIAL_DELAY_MS: u64 = 1_000;
const DEFAULT_RECONNECT_MAX_DELAY_MS: u64 = 30_000;
const DEFAULT_RECONNECT_MAX_RETRIES: u32 = 5;

/// Reconnection of dropped SSE streams (the GET stream, and response streams that carry event ids).
#[derive(Clone, Debug, Default)]
pub struct StreamableHttpReconnectOptions {
    /// Delay before the first reconnection attempt, unless the server sent a `retry` field.
    pub initial_delay_ms: Option<u64>,
    /// Upper bound for the exponential backoff.
    pub max_delay_ms: Option<u64>,
    /// Consecutive failed attempts before giving up on a stream.
    pub max_retries: Option<u32>,
}

/// How to reach the server.
pub struct StreamableHttpTransportOptions {
    pub url: url::Url,
    pub headers: HeaderMap,
    pub fetch: Arc<dyn McpFetch>,
    /// Open the server-to-client GET stream after initialization. Default: true.
    pub open_get_stream: bool,
    pub max_message_bytes: Option<usize>,
    pub auth_provider: Option<Arc<dyn AuthProvider>>,
    pub reconnect: StreamableHttpReconnectOptions,
}

impl StreamableHttpTransportOptions {
    /// Options for `url` through `fetch`, with the GET stream enabled.
    pub fn new(url: url::Url, fetch: Arc<dyn McpFetch>) -> Self {
        Self {
            url,
            headers: HeaderMap::new(),
            fetch,
            open_get_stream: true,
            max_message_bytes: None,
            auth_provider: None,
            reconnect: StreamableHttpReconnectOptions::default(),
        }
    }
}

/// The state a stream task needs after the borrow that started it has ended.
pub struct Core {
    url: url::Url,
    options: StreamableHttpTransportOptions,
    events: Arc<TransportEvents>,
    /// Aborted by `close()`, which ends every stream and every reconnect wait.
    close_signal: AbortController,
    session_id: Mutex<Option<String>>,
    protocol_version: Mutex<Option<String>>,
    /// Access token of the latest request, which `close()` reuses instead of asking the provider.
    last_token: Mutex<Option<String>>,
    get_stream_started: AtomicBool,
    closed: AtomicBool,
}

impl Core {
    fn max_message_bytes(&self) -> usize {
        self.options
            .max_message_bytes
            .unwrap_or(DEFAULT_MAX_MESSAGE_BYTES)
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn session_id(&self) -> Option<String> {
        self.session_id.lock().expect("session").clone()
    }

    /// The headers of one request: configured ones, then the per-request ones, then the session and
    /// protocol version, then the bearer token.
    fn build_headers(&self, extra: &HeaderMap, token: Option<&str>) -> HeaderMap {
        let mut headers = self.options.headers.clone();
        for (name, value) in extra.iter() {
            headers.set(name, value);
        }
        if let Some(session) = self.session_id.lock().expect("session").as_deref() {
            headers.set("Mcp-Session-Id", session);
        }
        if let Some(version) = self.protocol_version.lock().expect("version").as_deref() {
            headers.set("MCP-Protocol-Version", version);
        }
        if let Some(token) = token {
            headers.set("Authorization", &format!("Bearer {token}"));
        }
        headers
    }

    /// Fetch with auth headers. A 401 (or a 403 asking for more scope) is handed to the auth provider
    /// once, and the request is retried with whatever credentials it left behind.
    ///
    /// `signal` only stops dispatch: getting a token or the authorization recovery can take a while,
    /// and a request its sender gave up on in the meantime must not reach the server. It does not
    /// abort the shared recovery, which other requests may wait for.
    async fn authorized_fetch(
        &self,
        method: &'static str,
        extra: &HeaderMap,
        body: Option<Vec<u8>>,
        signal: Option<&AbortSignal>,
    ) -> Result<McpHttpResponse, McpError> {
        let mut attempt = 0;
        loop {
            let token = match &self.options.auth_provider {
                Some(provider) => provider.token().await?,
                None => None,
            };
            *self.last_token.lock().expect("token") = token.clone();
            if signal.is_some_and(AbortSignal::is_aborted) {
                return Err(McpError::aborted());
            }
            let headers = self.build_headers(extra, token.as_deref());
            let request = McpHttpRequest {
                method,
                url: self.url.clone(),
                headers,
                body: body.clone(),
                signal: Some(self.close_signal.signal()),
            };
            let mut response = self.options.fetch.fetch(request).await?;
            let retry = attempt == 0
                && self.options.auth_provider.is_some()
                && needs_authorization(response.status, &response.headers);
            if !retry {
                return Ok(response);
            }
            let Some(provider) = self.options.auth_provider.clone() else {
                return Ok(response);
            };
            let context = UnauthorizedContext {
                status: response.status,
                headers: response.headers.clone(),
                server_url: self.url.clone(),
                fetch: Arc::clone(&self.options.fetch),
                token: token.clone(),
            };
            response.discard();
            provider.on_unauthorized(context).await?;
            attempt += 1;
        }
    }

    async fn check_response(&self, response: &mut McpHttpResponse) -> Result<(), McpError> {
        if response.is_ok() {
            return Ok(());
        }
        let status = response.status;
        let body = read_body_text(response, MAX_ERROR_BODY_BYTES).await;
        if status == 401 {
            return Err(McpError::AuthRequired {
                body,
                www_authenticate: response.headers.get("www-authenticate").map(str::to_string),
            });
        }
        if status == 404 && self.session_id().is_some() {
            return Err(McpError::SessionExpired { body });
        }
        Err(McpError::Http {
            status,
            message: describe_http_failure(status, &body),
            body,
        })
    }

    fn capture_session(&self, response: &McpHttpResponse) {
        if let Some(session) = response.headers.get("mcp-session-id") {
            *self.session_id.lock().expect("session") = Some(session.to_string());
        }
    }

    /// Open the server-to-client GET stream. `Ok(None)` when the server answers 405 (no GET stream).
    async fn open_sse_stream(
        &self,
        last_event_id: Option<&str>,
    ) -> Result<Option<BodyStream>, McpError> {
        let mut extra = HeaderMap::new();
        extra.set("accept", "text/event-stream");
        if let Some(last_event_id) = last_event_id {
            extra.set("last-event-id", last_event_id);
        }
        let mut response = self.authorized_fetch("GET", &extra, None, None).await?;
        if response.status == 405 {
            response.discard();
            return Ok(None);
        }
        self.check_response(&mut response).await?;
        self.capture_session(&response);
        let type_name = content_type(&response.headers);
        let status = response.status;
        if type_name.as_deref() != Some("text/event-stream") {
            response.discard();
            return Err(McpError::Http {
                status,
                message: format!(
                    "Unsupported MCP GET response content type: {}",
                    type_name.as_deref().unwrap_or("missing")
                ),
                body: String::new(),
            });
        }
        match response.body.take() {
            Some(body) => Ok(Some(body)),
            None => Ok(None),
        }
    }

    /// Keep the server-to-client stream open, reconnecting with backoff when it drops.
    async fn run_get_stream(self: Arc<Self>) {
        let mut cursor = StreamCursor::default();
        let mut attempt: u32 = 0;
        while !self.is_closed() {
            let opened_at = tokio::time::Instant::now();
            match self.open_sse_stream(cursor.last_event_id.as_deref()).await {
                // The server does not offer a GET stream.
                Ok(None) => return,
                Ok(Some(body)) => match self.consume_sse(body, &mut cursor, None).await {
                    Ok(_) => {
                        // A stream that stayed up for a while counts as healthy, even if it was idle.
                        if cursor.received || opened_at.elapsed() > self.max_delay() {
                            attempt = 0;
                        }
                    }
                    Err(error) => {
                        if self.is_closed() {
                            return;
                        }
                        if !self.is_retryable(&error) {
                            self.events.emit_error(&error);
                            return;
                        }
                    }
                },
                Err(error) => {
                    if self.is_closed() {
                        return;
                    }
                    if !self.is_retryable(&error) {
                        self.events.emit_error(&error);
                        return;
                    }
                }
            }
            cursor.received = false;
            if attempt >= self.max_retries() {
                self.events.emit_error(&McpError::transport(
                    "MCP server-to-client stream dropped and could not be reopened",
                ));
                return;
            }
            let delay = self.reconnect_delay(attempt, cursor.retry_ms);
            attempt += 1;
            if !self.sleep(delay).await {
                return;
            }
        }
    }

    /// Read an SSE stream, dispatching its JSON-RPC messages and updating `cursor`. Returns whether
    /// the stream carried the response to `watch`, which is how a response stream knows its request
    /// was answered rather than truncated.
    async fn consume_sse(
        &self,
        body: BodyStream,
        cursor: &mut StreamCursor,
        watch: Option<&JsonRpcId>,
    ) -> Result<bool, McpError> {
        let max_event_bytes = self.max_message_bytes();
        let mut events: Vec<SseEvent> = Vec::new();
        let mut last_id: Option<String> = None;
        let mut retry_ms: Option<u64> = None;
        {
            let options = ConsumeSseOptions {
                max_event_bytes: Some(max_event_bytes),
                on_event: Box::new(|event| events.push(event)),
                on_id: Some(Box::new(|id| last_id = Some(id.to_string()))),
                on_retry: Some(Box::new(|delay| retry_ms = Some(delay))),
            };
            consume_sse_stream(body, options).await?;
        }
        let mut answered = false;
        let mut reported: Vec<McpError> = Vec::new();
        let mut messages: Vec<JsonRpcMessage> = Vec::new();
        for event in events {
            cursor.received = true;
            // Events without data prime resumption; other event types are not JSON-RPC.
            if event.data.trim().is_empty()
                || event.event.as_deref().is_some_and(|name| name != "message")
            {
                continue;
            }
            match parse_json_rpc_text(&event.data) {
                Ok(message) => {
                    if let (Some(watch), JsonRpcMessage::Response(response)) = (watch, &message) {
                        if *response.id() == *watch
                            || normalize_own_request_id(response.id()) == *watch
                        {
                            answered = true;
                        }
                    }
                    messages.push(message);
                }
                Err(error) => reported.push(error),
            }
        }
        if last_id.is_some() {
            cursor.last_event_id = last_id;
        }
        if retry_ms.is_some() {
            cursor.retry_ms = retry_ms;
        }
        for error in reported {
            self.events.emit_error(&error);
        }
        for message in &messages {
            self.events.emit_message(message);
        }
        Ok(answered)
    }

    /// Read the SSE stream answering one request, resuming it when it ends before the reply.
    async fn consume_response_stream(self: Arc<Self>, body: BodyStream, request_id: JsonRpcId) {
        let mut cursor = StreamCursor::default();
        let mut stream = Some(body);
        let mut failure: Option<McpError> = None;
        let mut attempt: u32 = 0;
        loop {
            let mut answered = false;
            if let Some(current) = stream.take() {
                match self
                    .consume_sse(current, &mut cursor, Some(&request_id))
                    .await
                {
                    Ok(seen) => answered = seen,
                    Err(error) => failure = Some(error),
                }
            }
            if answered || self.is_closed() {
                return;
            }
            if let Some(error) = &failure {
                if !self.is_retryable(error) {
                    break;
                }
            }
            if cursor.last_event_id.is_none() || attempt >= self.max_retries() {
                break;
            }
            if cursor.received {
                attempt = 0;
            }
            cursor.received = false;
            let delay = self.reconnect_delay(attempt, cursor.retry_ms);
            attempt += 1;
            if !self.sleep(delay).await {
                return;
            }
            match self.open_sse_stream(cursor.last_event_id.as_deref()).await {
                Ok(Some(body)) => {
                    failure = None;
                    stream = Some(body);
                }
                Ok(None) => break,
                Err(error) => {
                    if !self.is_retryable(&error) {
                        failure = Some(error);
                        break;
                    }
                    failure = Some(error);
                }
            }
        }
        if self.is_closed() {
            return;
        }
        let reason = match &failure {
            Some(error) => error.to_string(),
            None => "stream ended without a response".to_string(),
        };
        self.events
            .emit_message(&JsonRpcMessage::Response(JsonRpcResponse::Error(
                JsonRpcErrorResponse {
                    id: request_id,
                    error: JsonRpcErrorObject {
                        code: codes::INTERNAL_ERROR,
                        message: format!("MCP response stream failed: {reason}"),
                        data: None,
                    },
                },
            )));
    }

    fn is_retryable(&self, error: &McpError) -> bool {
        match error {
            McpError::Http { status, .. } => is_transient_status(*status),
            // A network failure, which the original sees as a `TypeError` from `fetch`.
            McpError::Io(_) => true,
            McpError::Transport(message) => {
                // `code.startsWith("E")` or `"UND_ERR"`: the original's duck-typed network errors.
                message.starts_with('E') || message.starts_with("UND_ERR")
            }
            _ => false,
        }
    }

    fn reconnect_delay(&self, attempt: u32, server_delay_ms: Option<u64>) -> Duration {
        if let Some(delay) = server_delay_ms {
            return Duration::from_millis(delay);
        }
        let initial = self
            .options
            .reconnect
            .initial_delay_ms
            .unwrap_or(DEFAULT_RECONNECT_INITIAL_DELAY_MS);
        let scaled = initial.saturating_mul(2u64.saturating_pow(attempt));
        Duration::from_millis(scaled.min(self.max_delay().as_millis() as u64))
    }

    fn max_delay(&self) -> Duration {
        Duration::from_millis(
            self.options
                .reconnect
                .max_delay_ms
                .unwrap_or(DEFAULT_RECONNECT_MAX_DELAY_MS),
        )
    }

    fn max_retries(&self) -> u32 {
        self.options
            .reconnect
            .max_retries
            .unwrap_or(DEFAULT_RECONNECT_MAX_RETRIES)
    }

    /// Resolves false when the transport closed while waiting.
    async fn sleep(&self, delay: Duration) -> bool {
        let signal = self.close_signal.signal();
        if signal.is_aborted() {
            return false;
        }
        tokio::select! {
            () = tokio::time::sleep(delay) => true,
            () = signal.cancelled() => false,
        }
    }

    fn start_get_stream(self: &Arc<Self>) {
        if !self.options.open_get_stream
            || self.get_stream_started.swap(true, Ordering::SeqCst)
            || self.is_closed()
        {
            return;
        }
        let core = Arc::clone(self);
        tokio::spawn(async move { core.run_get_stream().await });
    }

    /// One `send`, on the shared core.
    async fn send(
        self: &Arc<Self>,
        message: JsonRpcMessage,
        options: McpTransportSendOptions,
    ) -> Result<(), McpError> {
        let mut extra = HeaderMap::new();
        extra.set("accept", "application/json, text/event-stream");
        extra.set("content-type", "application/json");
        let body = message.to_line().into_bytes();
        let mut response = self
            .authorized_fetch("POST", &extra, Some(body), options.signal.as_ref())
            .await?;
        self.check_response(&mut response).await?;
        self.capture_session(&response);

        let request_id = match &message {
            JsonRpcMessage::Request(JsonRpcRequest { id, .. }) => Some(id.clone()),
            _ => None,
        };
        let Some(request_id) = request_id else {
            // Notifications and responses are acknowledged with 202 and carry no reply; ignore any
            // body.
            response.discard();
            // The server-to-client stream may only open once the session is initialized.
            if message.method() == Some("notifications/initialized") {
                self.start_get_stream();
            }
            return Ok(());
        };
        if response.status == 202 || response.status == 204 {
            return Err(McpError::Http {
                status: response.status,
                message: format!(
                    "MCP server accepted request {} without a response",
                    message.method().unwrap_or("")
                ),
                body: String::new(),
            });
        }
        let type_name = content_type(&response.headers);
        let status = response.status;
        match type_name.as_deref() {
            Some("application/json") => {
                let max_bytes = self.max_message_bytes();
                let text = read_body_text(&mut response, max_bytes + 1).await;
                if text.len() > max_bytes {
                    return Err(McpError::transport(format!(
                        "MCP JSON response exceeds {max_bytes} bytes"
                    )));
                }
                let value: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
                    McpError::transport(format!("Invalid JSON in MCP response: {error}"))
                })?;
                let items = match value {
                    serde_json::Value::Array(items) => items,
                    other => vec![other],
                };
                for item in items {
                    self.events.emit_message(&parse_json_rpc_message(item)?);
                }
                Ok(())
            }
            Some("text/event-stream") => {
                let Some(body) = response.body.take() else {
                    return Err(McpError::Http {
                        status,
                        message: "Unsupported MCP response content type: missing".into(),
                        body: String::new(),
                    });
                };
                let core = Arc::clone(self);
                tokio::spawn(async move {
                    core.consume_response_stream(body, request_id).await;
                });
                Ok(())
            }
            other => {
                response.discard();
                Err(McpError::Http {
                    status,
                    message: format!(
                        "Unsupported MCP response content type: {}",
                        other.unwrap_or("missing")
                    ),
                    body: String::new(),
                })
            }
        }
    }

    /// Close: abort every stream, then tell the server to drop the session.
    async fn close(self: &Arc<Self>) -> Result<(), McpError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.close_signal.abort("closed");
        if self.session_id().is_some() {
            // Best effort: the session expires on the server anyway. The auth provider may refresh
            // tokens over the network, so it is not asked here and closing never waits for a refresh.
            let token = self.last_token.lock().expect("token").clone();
            let headers = self.build_headers(&HeaderMap::new(), token.as_deref());
            let request = McpHttpRequest {
                method: "DELETE",
                url: self.url.clone(),
                headers,
                body: None,
                signal: None,
            };
            let fetch = Arc::clone(&self.options.fetch);
            let _ = tokio::time::timeout(Duration::from_millis(1_000), async {
                if let Ok(mut response) = fetch.fetch(request).await {
                    response.discard();
                }
            })
            .await;
        }
        self.events.emit_close();
        Ok(())
    }
}

/// A server reached over Streamable HTTP.
pub struct StreamableHttpTransport {
    core: Arc<Core>,
    started: AtomicBool,
}

impl StreamableHttpTransport {
    pub fn new(options: StreamableHttpTransportOptions) -> Self {
        let core = Core {
            url: options.url.clone(),
            events: Arc::new(TransportEvents::new()),
            close_signal: AbortController::new(),
            session_id: Mutex::new(None),
            protocol_version: Mutex::new(None),
            last_token: Mutex::new(None),
            get_stream_started: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            options,
        };
        Self {
            core: Arc::new(core),
            started: AtomicBool::new(false),
        }
    }

    /// The session id the server assigned, once it has.
    pub fn session_id(&self) -> Option<String> {
        self.core.session_id()
    }

    /// The listener registry, so a wrapper can re-emit through it.
    pub fn events(&self) -> &Arc<TransportEvents> {
        &self.core.events
    }
}

#[async_trait::async_trait]
impl McpTransport for StreamableHttpTransport {
    async fn start(&self) -> Result<(), McpError> {
        if self.started.swap(true, Ordering::SeqCst) {
            return Err(McpError::transport(
                "MCP Streamable HTTP transport already started",
            ));
        }
        if self.core.is_closed() {
            return Err(McpError::connection_closed());
        }
        Ok(())
    }

    fn set_protocol_version(&self, version: &str) {
        *self.core.protocol_version.lock().expect("version") = Some(version.to_string());
    }

    async fn send(
        &self,
        message: JsonRpcMessage,
        options: McpTransportSendOptions,
    ) -> Result<(), McpError> {
        if !self.started.load(Ordering::SeqCst) || self.core.is_closed() {
            return Err(McpError::connection_closed());
        }
        self.core.send(message, options).await
    }

    async fn close(&self) -> Result<(), McpError> {
        self.core.close().await
    }

    fn on_message(&self, listener: TransportMessageListener) -> ListenerGuard {
        self.core.events.on_message(listener)
    }

    fn on_error(&self, listener: TransportErrorListener) -> ListenerGuard {
        self.core.events.on_error(listener)
    }

    fn on_close(&self, listener: TransportCloseListener) -> ListenerGuard {
        self.core.events.on_close(listener)
    }
}

/// A stream's resumption state.
#[derive(Default)]
struct StreamCursor {
    last_event_id: Option<String>,
    retry_ms: Option<u64>,
    /// Whether the stream delivered any event since it was (re)opened.
    received: bool,
}

fn content_type(headers: &HeaderMap) -> Option<String> {
    headers
        .get("content-type")
        .map(|value| value.split(';').next().unwrap_or("").trim().to_lowercase())
}

/// 401, or 403 with an `insufficient_scope` bearer challenge (step-up authorization).
fn needs_authorization(status: u16, headers: &HeaderMap) -> bool {
    if status == 401 {
        return true;
    }
    if status != 403 {
        return false;
    }
    challenge_reports_insufficient_scope(headers.get("www-authenticate").unwrap_or(""))
}

/// `/(?:^|[\s,])error="?insufficient_scope"?/i`: a parameter boundary before `error`, and the end of
/// the value.
fn challenge_reports_insufficient_scope(challenge: &str) -> bool {
    let lowered = challenge.to_ascii_lowercase();
    for needle in ["error=\"insufficient_scope\"", "error=insufficient_scope"] {
        let mut search = lowered.as_str();
        while let Some(index) = search.find(needle) {
            let before_ok = index == 0
                || search[..index]
                    .chars()
                    .next_back()
                    .is_some_and(|character| character.is_whitespace() || character == ',');
            let rest = &search[index + needle.len()..];
            let after_ok = if needle.ends_with('"') {
                true
            } else {
                rest.is_empty()
                    || rest
                        .chars()
                        .next()
                        .is_some_and(|character| character.is_whitespace() || character == ',')
            };
            if before_ok && after_ok {
                return true;
            }
            search = &search[index + 1..];
        }
    }
    false
}

/// Statuses worth retrying when a stream fails to (re)open.
fn is_transient_status(status: u16) -> bool {
    status == 408 || status == 429 || status >= 500
}

/// `MCP HTTP request failed with status N: <body excerpt>`, the body cut to 500 characters.
fn describe_http_failure(status: u16, body: &str) -> String {
    let text = crate::js_string::trim(body);
    let snippet = if text.chars().count() > ERROR_MESSAGE_BODY_CHARS {
        let kept: String = text.chars().take(ERROR_MESSAGE_BODY_CHARS - 3).collect();
        format!("{kept}...")
    } else {
        text.to_string()
    };
    if snippet.is_empty() {
        format!("MCP HTTP request failed with status {status}")
    } else {
        format!("MCP HTTP request failed with status {status}: {snippet}")
    }
}

/// Read a response body as text, stopping at `max_bytes`. Used for error bodies and JSON replies.
async fn read_body_text(response: &mut McpHttpResponse, max_bytes: usize) -> String {
    let Some(mut body) = response.body.take() else {
        return String::new();
    };
    let mut text = String::new();
    let mut remaining = max_bytes;
    while let Some(chunk) = body.recv().await {
        let Ok(chunk) = chunk else {
            break;
        };
        if chunk.len() >= remaining {
            text.push_str(&String::from_utf8_lossy(&chunk[..remaining]));
            break;
        }
        remaining -= chunk.len();
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_403_counts_as_needing_authorization_only_for_insufficient_scope() {
        let mut headers = HeaderMap::new();
        headers.set(
            "www-authenticate",
            "Bearer error=\"insufficient_scope\", scope=\"files:write\"",
        );
        assert!(needs_authorization(403, &headers));
        headers.set("www-authenticate", "Bearer realm=\"mcp\"");
        assert!(!needs_authorization(403, &headers));
        assert!(needs_authorization(401, &headers));
        assert!(!needs_authorization(500, &headers));
    }

    #[test]
    fn an_unquoted_scope_challenge_on_a_parameter_boundary_matches() {
        assert!(challenge_reports_insufficient_scope(
            "Bearer error=insufficient_scope"
        ));
        assert!(challenge_reports_insufficient_scope(
            "Bearer,error=insufficient_scope"
        ));
        assert!(!challenge_reports_insufficient_scope(
            "Bearer xerror=insufficient_scope"
        ));
        assert!(!challenge_reports_insufficient_scope(
            "Bearer error=insufficient_scope_extra"
        ));
    }

    #[test]
    fn http_failures_name_the_status_and_an_excerpt() {
        assert_eq!(
            describe_http_failure(500, "  boom  "),
            "MCP HTTP request failed with status 500: boom"
        );
        assert_eq!(
            describe_http_failure(418, ""),
            "MCP HTTP request failed with status 418"
        );
        let long = describe_http_failure(500, &"x".repeat(600));
        assert!(long.ends_with("..."));
        assert_eq!(
            long.chars().count(),
            "MCP HTTP request failed with status 500: ".chars().count() + 500
        );
    }

    #[test]
    fn transient_statuses_are_the_ones_worth_retrying() {
        assert!(is_transient_status(408));
        assert!(is_transient_status(429));
        assert!(is_transient_status(503));
        assert!(!is_transient_status(400));
        assert!(!is_transient_status(404));
    }
}
