// The Codex WebSocket transport: `connectWebSocket`, `acquireWebSocket`, `parseWebSocket`, the
// session connection cache and the continuation delta in `api/openai-codex-responses.ts`.
//
// This is the transport the adapter prefers and the one it falls back from, so its failure paths are
// behaviour, not plumbing:
//
//   * **The connection cache is per session and per account.** A later request in the same session
//     reuses the socket, which is what lets the server keep the previous response and lets the next
//     request send only a delta. A socket is closed on idle (5 min), on age (45 min, so a long
//     response cannot outlive the server's own 60 min cutoff), or when a request fails.
//   * **`busy` is a decision, not a lock.** A second request that arrives while the cached socket is
//     in use opens its own socket instead of waiting, and does not replace the cached one.
//   * **The continuation is only sent when the transcript continues the previous one.** The delta is
//     computed by comparing the bodies with `input` and `previous_response_id` removed, so any change
//     to a model, a tool or the temperature sends the whole context again.
//
// ## Why the socket is a trait
//
// The original reads `globalThis.WebSocket` - which is exactly how its own tests replace the
// transport - and its listener contract (`addEventListener("message"|"error"|"close")`) has no Rust
// equivalent that a test can substitute. [`WebSocketTransport`] is that substitution point, the same
// shape [`crate::http::HttpClient`] is for `fetch`, and [`WebSocketConnection`] is pull-based because
// the port's consumer is a loop rather than an event handler.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use dpi_ai_core::{CancelToken, json::JsonObject, json::JsonValue};
use tokio::time::{sleep, timeout};

use crate::codex::errors::{CodexError, WEBSOCKET_MESSAGE_TOO_BIG_CLOSE_CODE};
use crate::codex::stats;

/// `SESSION_WEBSOCKET_CACHE_TTL_MS`: how long an idle socket is kept.
pub const SESSION_WEBSOCKET_CACHE_TTL_MS: f64 = 5.0 * 60.0 * 1000.0;

/// `SESSION_WEBSOCKET_MAX_AGE_MS`: how long a socket is used before a fresh one is opened.
///
/// The server closes a socket after 60 minutes even mid-response, and the in-flight response is lost;
/// 45 minutes leaves 15 for a long reply.
pub const SESSION_WEBSOCKET_MAX_AGE_MS: f64 = 45.0 * 60.0 * 1000.0;

/// `DEFAULT_WEBSOCKET_CONNECT_TIMEOUT_MS`.
pub const DEFAULT_WEBSOCKET_CONNECT_TIMEOUT_MS: f64 = 15_000.0;

/// What a transport needs to open one socket: the header set is the WebSocket one, not the SSE one.
pub struct WebSocketConnectRequest {
    /// The `ws`/`wss` URL.
    pub url: String,
    /// The handshake headers, in wire order.
    pub headers: dpi_ai_core::json::OrderedMap<String>,
    /// `websocketConnectTimeoutMs`, or the default. `0` disables the timeout, as `setTimeout(…, 0)`
    /// skips it in the original.
    pub connect_timeout_ms: Option<f64>,
    /// The caller's cancellation flag.
    pub cancel: Option<CancelToken>,
}

/// An open socket.
///
/// `send` takes `&self` so a cached connection can be shared: the original's socket is one object
/// handed to one request at a time, which the cache's `busy` flag enforces on both sides.
#[async_trait::async_trait]
pub trait WebSocketConnection: Send + Sync {
    /// Sends one text frame.
    async fn send_text(&self, text: &str) -> Result<(), CodexError>;
    /// The next text frame, or `None` when the socket ended.
    ///
    /// A close frame is reported as [`CodexError::Close`], because the original's `close` event is
    /// what carries its code and reason.
    async fn next_text(&self) -> Option<Result<String, CodexError>>;
    /// Closes the socket, ignoring a transport that is already gone.
    async fn close(&self, code: u16, reason: &str);
    /// `readyState`, when the runtime exposes one; `None` means the socket is assumed open.
    fn ready_state(&self) -> Option<i64>;
}

/// The `globalThis.WebSocket` injection point.
#[async_trait::async_trait]
pub trait WebSocketTransport: Send + Sync {
    /// Opens a socket, resolving once the handshake succeeded.
    async fn connect(
        &self,
        request: WebSocketConnectRequest,
    ) -> Result<Arc<dyn WebSocketConnection>, CodexError>;
}

/// The reference transport: `tokio-tungstenite` over rustls with the webpki root store.
#[derive(Clone, Debug, Default)]
pub struct TungsteniteTransport;

#[async_trait::async_trait]
impl WebSocketTransport for TungsteniteTransport {
    async fn connect(
        &self,
        request: WebSocketConnectRequest,
    ) -> Result<Arc<dyn WebSocketConnection>, CodexError> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut handshake = request
            .url
            .as_str()
            .into_client_request()
            .map_err(|error| CodexError::Message(error.to_string()))?;
        for (name, value) in request.headers.iter() {
            let name =
                tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(name.as_bytes())
                    .map_err(|error| CodexError::Message(error.to_string()))?;
            let value = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(value)
                .map_err(|error| CodexError::Message(error.to_string()))?;
            handshake.headers_mut().insert(name, value);
        }
        let connect = async {
            tokio_tungstenite::connect_async(handshake)
                .await
                .map_err(|error| CodexError::Message(error.to_string()))
        };
        let (socket, _response) = match request.connect_timeout_ms {
            Some(connect_timeout_ms) if connect_timeout_ms > 0.0 => {
                match timeout(
                    Duration::from_secs_f64(connect_timeout_ms / 1000.0),
                    connect,
                )
                .await
                {
                    Ok(result) => result?,
                    Err(_) => {
                        return Err(CodexError::Message(format!(
                            "WebSocket connect timeout after {connect_timeout_ms}ms"
                        )));
                    }
                }
            }
            _ => connect.await?,
        };
        let mut socket = socket;
        if request
            .cancel
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
        {
            socket.close(None).await.ok();
            return Err(CodexError::Message("Request was aborted".to_string()));
        }
        Ok(Arc::new(TungsteniteConnection {
            socket: tokio::sync::Mutex::new(socket),
        }))
    }
}

/// One `tokio-tungstenite` socket.
struct TungsteniteConnection {
    socket: tokio::sync::Mutex<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
}

#[async_trait::async_trait]
impl WebSocketConnection for TungsteniteConnection {
    async fn send_text(&self, text: &str) -> Result<(), CodexError> {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        let mut socket = self.socket.lock().await;
        socket
            .send(Message::Text(text.to_string().into()))
            .await
            .map_err(|error| CodexError::Message(error.to_string()))
    }

    async fn next_text(&self) -> Option<Result<String, CodexError>> {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message;
        let mut socket = self.socket.lock().await;
        loop {
            match socket.next().await {
                None => return None,
                Some(Ok(Message::Text(text))) => return Some(Ok(text.to_string())),
                Some(Ok(Message::Binary(bytes))) => {
                    return Some(String::from_utf8(bytes.to_vec()).map_err(|error| {
                        CodexError::Protocol(format!("Invalid Codex WebSocket JSON: {error}"))
                    }));
                }
                // Ping/pong are the protocol's own; the stream answers a ping on the next flush.
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Close(frame))) => {
                    let (code, reason) = match frame {
                        Some(frame) => {
                            #[allow(clippy::cast_possible_truncation)]
                            let code = u16::from(frame.code);
                            (Some(code), Some(frame.reason.to_string()))
                        }
                        None => (None, None),
                    };
                    return Some(Err(close_error(
                        code,
                        reason.as_deref().filter(|reason| !reason.is_empty()),
                    )));
                }
                Some(Ok(Message::Frame(_))) => continue,
                Some(Err(error)) => {
                    return Some(Err(CodexError::Message(error.to_string())));
                }
            }
        }
    }

    async fn close(&self, code: u16, reason: &str) {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;
        let mut socket = self.socket.lock().await;
        let frame = CloseFrame {
            code: code.into(),
            reason: reason.to_string().into(),
        };
        socket.send(Message::Close(Some(frame))).await.ok();
    }

    fn ready_state(&self) -> Option<i64> {
        // `tokio-tungstenite`'s stream has no `readyState`; it reports a closed socket by ending the
        // message stream, so the socket counts as reusable until then - which is what the original
        // does for a runtime that exposes no `readyState`.
        None
    }
}

/// `extractWebSocketCloseError`: the message and fields a close event carries.
fn close_error(code: Option<u16>, reason: Option<&str>) -> CodexError {
    let code_text = code.map(|code| format!(" {code}")).unwrap_or_default();
    let mut reason_text = reason
        .filter(|reason| !reason.is_empty())
        .map(|reason| format!(" {reason}"))
        .unwrap_or_default();
    if reason_text.is_empty() && code == Some(WEBSOCKET_MESSAGE_TOO_BIG_CLOSE_CODE) {
        reason_text = " message too big".to_string();
    }
    CodexError::Close {
        message: format!("WebSocket closed{code_text}{reason_text}")
            .trim()
            .to_string(),
        code,
        reason: reason.map(str::to_string),
    }
}

/// `CachedWebSocketContinuationState`: what a cached socket remembers about its last request.
#[derive(Clone, Debug)]
pub(crate) struct Continuation {
    /// The whole body of the request that ran on this socket.
    pub last_request_body: JsonObject,
    /// The response id the server answered with.
    pub last_response_id: String,
    /// The input items the response added, for the prefix comparison.
    pub last_response_items: Vec<JsonValue>,
}

/// `CachedWebSocketConnection`: one session's socket for one account.
pub(crate) struct CachedConnection {
    pub(crate) socket: Arc<dyn WebSocketConnection>,
    pub(crate) busy: bool,
    pub(crate) created_at: f64,
    pub(crate) continuation: Option<Continuation>,
}

/// The session cache: `websocketSessionCache`, keyed by session and then by account.
type SessionCache = HashMap<String, HashMap<String, Arc<Mutex<CachedConnection>>>>;

fn session_cache() -> MutexGuard<'static, SessionCache> {
    static CACHE: OnceLock<Mutex<SessionCache>> = OnceLock::new();
    CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("the Codex socket cache is not poisoned")
}

/// `acquireWebSocket`'s result: the socket to use, and how to give it back.
pub(crate) struct AcquiredSocket {
    /// The socket to send the request frame on.
    pub socket: Arc<dyn WebSocketConnection>,
    /// The cache entry, when the socket is cached (a continuation can be recorded on it).
    pub entry: Option<Arc<Mutex<CachedConnection>>>,
    /// Whether the socket came from the cache.
    pub reused: bool,
}

impl AcquiredSocket {
    /// `release({keep})`: keep the socket for the session, or close and forget it.
    ///
    /// `keep` is false for every failure and for an aborted request, which is what keeps a broken
    /// socket from serving the next request.
    pub(crate) async fn release(self, keep: bool, session_id: Option<&str>, account_id: &str) {
        let Some(entry) = self.entry else {
            close_silently(&self.socket).await;
            return;
        };
        let socket = cached_socket(&entry);
        if !keep || !is_reusable(socket.as_ref()) {
            close_silently(&socket).await;
            if let Some(session_id) = session_id {
                forget_cached(session_id, account_id, &entry);
            }
            return;
        }
        set_busy(&entry, false);
        if let Some(session_id) = session_id {
            schedule_session_expiry(session_id, account_id, entry);
        }
    }
}

/// `acquireWebSocket`: a cached socket when the session has an idle one, else a new one.
pub(crate) async fn acquire_websocket(
    transport: &dyn WebSocketTransport,
    connect: WebSocketConnectRequest,
    session_id: Option<&str>,
    account_id: &str,
    now_ms: f64,
) -> Result<AcquiredSocket, CodexError> {
    let Some(session_id) = session_id else {
        let socket = transport.connect(connect).await?;
        return Ok(AcquiredSocket {
            socket,
            entry: None,
            reused: false,
        });
    };
    ensure_session_cleanup_registered();

    let cached = session_cache()
        .get(session_id)
        .and_then(|accounts| accounts.get(account_id).cloned());
    if let Some(cached) = cached {
        let (busy, expired, reusable_useful) = {
            let entry = cached.lock().expect("not poisoned");
            (
                entry.busy,
                now_ms - entry.created_at >= SESSION_WEBSOCKET_MAX_AGE_MS,
                is_reusable(entry.socket.as_ref()),
            )
        };
        if !busy && expired {
            let socket = cached_socket(&cached);
            close_with(&socket, 1000, "connection_age_limit").await;
            forget_cached(session_id, account_id, &cached);
        } else if !busy && reusable_useful {
            set_busy(&cached, true);
            let socket = cached_socket(&cached);
            return Ok(AcquiredSocket {
                socket,
                entry: Some(cached),
                reused: true,
            });
        }
        if busy {
            let socket = transport.connect(connect).await?;
            return Ok(AcquiredSocket {
                socket,
                entry: None,
                reused: false,
            });
        }
        if !reusable_useful {
            let socket = cached_socket(&cached);
            close_silently(&socket).await;
            forget_cached(session_id, account_id, &cached);
        }
    }

    let socket = transport.connect(connect).await?;
    let entry = Arc::new(Mutex::new(CachedConnection {
        socket: socket.clone(),
        busy: true,
        created_at: now_ms,
        continuation: None,
    }));
    session_cache()
        .entry(session_id.to_string())
        .or_default()
        .insert(account_id.to_string(), entry.clone());
    Ok(AcquiredSocket {
        socket,
        entry: Some(entry),
        reused: false,
    })
}

/// `registerSessionResourceCleanup(closeOpenAICodexWebSocketSessions)`: close the cached sockets at
/// session teardown.
///
/// The original registers this once at module load. Registration is lazy here, on the first cached
/// socket, so importing the module has no global side effect; a second call is a no-op.
fn ensure_session_cleanup_registered() {
    static REGISTERED: OnceLock<()> = OnceLock::new();
    REGISTERED.get_or_init(|| {
        let _ = crate::session_resources::register_session_resource_cleanup(
            close_openai_codex_websocket_sessions,
        );
    });
}

/// `closeOpenAICodexWebSocketSessions`: close the cached sockets of one session, or of all.
pub fn close_openai_codex_websocket_sessions(session_id: Option<&str>) {
    let entries: Vec<Arc<Mutex<CachedConnection>>> = match session_id {
        Some(session_id) => {
            let mut cache = session_cache();
            let removed = cache.remove(session_id).unwrap_or_default();
            removed.into_values().collect()
        }
        None => {
            let mut cache = session_cache();
            let all = std::mem::take(&mut *cache);
            all.into_values().flat_map(HashMap::into_values).collect()
        }
    };
    for entry in entries {
        let socket = cached_socket(&entry);
        // `closeWebSocketSilently(socket, 1000, "debug_close")`, without a runtime to await on when a
        // caller runs this from a synchronous teardown.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move { close_with(&socket, 1000, "debug_close").await });
        }
    }
}

/// `scheduleSessionWebSocketExpiry`: close the socket when it stays idle for the cache TTL.
fn schedule_session_expiry(
    session_id: &str,
    account_id: &str,
    entry: Arc<Mutex<CachedConnection>>,
) {
    let session = session_id.to_string();
    let account = account_id.to_string();
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        sleep(Duration::from_secs_f64(
            SESSION_WEBSOCKET_CACHE_TTL_MS / 1000.0,
        ))
        .await;
        if entry.lock().expect("not poisoned").busy {
            return;
        }
        let socket = cached_socket(&entry);
        close_with(&socket, 1000, "idle_timeout").await;
        forget_cached(&session, &account, &entry);
    });
}

/// Removes an entry, and its session when it was the last one.
fn forget_cached(session_id: &str, account_id: &str, entry: &Arc<Mutex<CachedConnection>>) {
    let mut cache = session_cache();
    let Some(accounts) = cache.get_mut(session_id) else {
        return;
    };
    let matches = accounts
        .get(account_id)
        .is_some_and(|cached| Arc::ptr_eq(cached, entry));
    if matches {
        accounts.remove(account_id);
    }
    if accounts.is_empty() {
        cache.remove(session_id);
    }
}

/// The socket a cache entry holds, with the entry's lock released.
fn cached_socket(entry: &Arc<Mutex<CachedConnection>>) -> Arc<dyn WebSocketConnection> {
    entry.lock().expect("not poisoned").socket.clone()
}

/// Sets an entry's `busy` flag, with the lock released before the caller awaits.
fn set_busy(entry: &Arc<Mutex<CachedConnection>>, busy: bool) {
    entry.lock().expect("not poisoned").busy = busy;
}

/// `isWebSocketReusable`: `readyState === 1`, or a runtime that exposes none.
fn is_reusable(socket: &dyn WebSocketConnection) -> bool {
    socket.ready_state().is_none_or(|state| state == 1)
}

/// `closeWebSocketSilently`: the original swallows a close on a socket that is already gone.
async fn close_silently(socket: &Arc<dyn WebSocketConnection>) {
    socket.close(1000, "done").await;
}

/// A close with an explicit reason.
async fn close_with(socket: &Arc<dyn WebSocketConnection>, code: u16, reason: &str) {
    socket.close(code, reason).await;
}

/// `getCachedWebSocketInputDelta`: the items this request adds to the cached context.
///
/// `None` when the previous body differs in anything but `input`/`previous_response_id`, or when the
/// new input does not start with the old input followed by the response's own items.
fn get_cached_websocket_input_delta(
    body: &JsonObject,
    continuation: &Continuation,
) -> Option<Vec<JsonValue>> {
    if !request_bodies_match_except_input(body, &continuation.last_request_body) {
        return None;
    }
    let current_input = input_of(body);
    let mut baseline = input_of(&continuation.last_request_body);
    baseline.extend(continuation.last_response_items.iter().cloned());
    if current_input.len() < baseline.len() {
        return None;
    }
    if current_input[..baseline.len()] != baseline[..] {
        return None;
    }
    Some(current_input[baseline.len()..].to_vec())
}

/// `requestBodyWithoutInput` compared member by member.
///
/// `JSON.stringify(a) === JSON.stringify(b)` in the original, which is order-sensitive; `JsonObject`'s
/// equality is too, so this compares the surviving members directly instead of building two strings.
fn request_bodies_match_except_input(left: &JsonObject, right: &JsonObject) -> bool {
    members_except_input(left) == members_except_input(right)
}

/// The members the comparison looks at, `input` and `previous_response_id` left out.
fn members_except_input(object: &JsonObject) -> Vec<(&str, &JsonValue)> {
    object
        .iter()
        .filter(|(key, _)| *key != "input" && *key != "previous_response_id")
        .collect()
}

/// The body's `input` items, empty when it has none.
fn input_of(body: &JsonObject) -> Vec<JsonValue> {
    body.get("input")
        .and_then(JsonValue::as_array)
        .map(<[JsonValue]>::to_vec)
        .unwrap_or_default()
}

/// The body's `input` item count.
fn input_len(body: &JsonObject) -> usize {
    body.get("input")
        .and_then(JsonValue::as_array)
        .map_or(0, <[JsonValue]>::len)
}

/// `buildCachedWebSocketRequestBody`: the delta request when the context continues, else the body.
pub(crate) fn build_cached_websocket_request_body(
    continuation: Option<&mut Continuation>,
    body: &JsonObject,
) -> JsonObject {
    let Some(continuation) = continuation else {
        return body.clone();
    };
    let delta = get_cached_websocket_input_delta(body, continuation);
    let Some(delta) = delta.filter(|_| !continuation.last_response_id.is_empty()) else {
        // The cache cannot continue this transcript: drop the state so the next request starts over.
        return body.clone();
    };
    let mut request = body.clone();
    request.insert(
        "previous_response_id",
        JsonValue::from(continuation.last_response_id.clone()),
    );
    request.insert("input", JsonValue::Array(delta));
    request
}

/// Whether the transport keeps the connection for later requests.
#[must_use]
pub(crate) fn uses_cached_context(transport: dpi_ai_core::Transport) -> bool {
    matches!(
        transport,
        dpi_ai_core::Transport::WebsocketCached | dpi_ai_core::Transport::Auto
    )
}

/// Books one request's counters into its session.
pub(crate) fn record_request(
    session_id: Option<&str>,
    request_body: &JsonObject,
    reused: bool,
    uses_cached_context: bool,
) {
    stats::record_request(
        session_id,
        stats::RequestCounters {
            reused,
            cached_context: uses_cached_context,
            store_true: request_body.get("store").and_then(JsonValue::as_bool) == Some(true),
            last_input_items: input_len(request_body) as u64,
            previous_response_id: request_body
                .get("previous_response_id")
                .and_then(JsonValue::as_str)
                .map(str::to_string),
        },
    );
}

/// `parseWebSocket`: the text frames of one response, already parsed.
///
/// The queue-and-wake machinery of the original's listener API is a pull loop here. What is kept is
/// the decision it encodes: a frame that is not JSON fails the response, and a socket that closes
/// after `response.completed` is a normal end, while one that closes before it is a close error.
pub(crate) struct CodexWebSocketStream {
    socket: Arc<dyn WebSocketConnection>,
    idle_timeout_ms: Option<f64>,
    saw_completion: bool,
    done: bool,
}

impl CodexWebSocketStream {
    /// A reader over one socket, with the per-frame idle timeout the caller's `timeoutMs` sets.
    pub(crate) fn new(socket: Arc<dyn WebSocketConnection>, idle_timeout_ms: Option<f64>) -> Self {
        Self {
            socket,
            idle_timeout_ms,
            saw_completion: false,
            done: false,
        }
    }

    /// The next event, `Ok(None)` at a clean end.
    pub(crate) async fn next_event(&mut self) -> Option<Result<JsonValue, CodexError>> {
        if self.done {
            return None;
        }
        let next = match self.idle_timeout_ms {
            Some(idle_timeout_ms) if idle_timeout_ms > 0.0 => {
                match timeout(
                    Duration::from_secs_f64(idle_timeout_ms / 1000.0),
                    self.socket.next_text(),
                )
                .await
                {
                    Ok(next) => next,
                    Err(_) => {
                        self.done = true;
                        close_with(&self.socket, 1000, "idle_timeout").await;
                        return Some(Err(CodexError::Message(format!(
                            "WebSocket idle timeout after {idle_timeout_ms}ms"
                        ))));
                    }
                }
            }
            _ => self.socket.next_text().await,
        };
        match next {
            None => {
                self.done = true;
                if self.saw_completion {
                    None
                } else {
                    Some(Err(close_error(None, None)))
                }
            }
            Some(Ok(text)) => {
                let parsed = match JsonValue::parse(&text) {
                    Ok(parsed) => parsed,
                    Err(error) => {
                        self.done = true;
                        return Some(Err(CodexError::Protocol(format!(
                            "Invalid Codex WebSocket JSON: {error}"
                        ))));
                    }
                };
                if let Some("response.completed" | "response.done" | "response.incomplete") =
                    parsed.get("type").and_then(JsonValue::as_str)
                {
                    self.saw_completion = true;
                    self.done = true;
                }
                Some(Ok(parsed))
            }
            // A close is rebuilt from its code and reason here, not by the transport: the
            // "message too big" wording and the trimmed message are the adapter's, and every
            // transport reports the same fields.
            Some(Err(CodexError::Close { code, reason, .. })) => {
                self.done = true;
                if self.saw_completion {
                    None
                } else {
                    Some(Err(close_error(code, reason.as_deref())))
                }
            }
            Some(Err(error)) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(json: &str) -> JsonObject {
        JsonValue::parse(json)
            .expect("body")
            .as_object()
            .cloned()
            .expect("object")
    }

    fn continuation(request: &str, id: &str, items: &str) -> Continuation {
        Continuation {
            last_request_body: body(request),
            last_response_id: id.to_string(),
            last_response_items: JsonValue::parse(items)
                .expect("items")
                .as_array()
                .map(<[JsonValue]>::to_vec)
                .unwrap_or_default(),
        }
    }

    #[test]
    fn a_continuing_transcript_sends_only_the_delta() {
        let mut state = continuation(
            r#"{"model":"m","input":[{"role":"user","content":"a"}]}"#,
            "resp_1",
            r#"[{"type":"message","id":"msg_1"}]"#,
        );
        let request = build_cached_websocket_request_body(
            Some(&mut state),
            &body(
                r#"{"model":"m","input":[{"role":"user","content":"a"},{"type":"message","id":"msg_1"},{"role":"user","content":"b"}]}"#,
            ),
        );
        assert_eq!(
            request
                .get("previous_response_id")
                .and_then(JsonValue::as_str),
            Some("resp_1")
        );
        let input = request
            .get("input")
            .and_then(JsonValue::as_array)
            .map(<[JsonValue]>::to_vec)
            .unwrap_or_default();
        assert_eq!(input.len(), 1);
        assert_eq!(
            input[0].get("content").and_then(JsonValue::as_str),
            Some("b")
        );
    }

    #[test]
    fn a_changed_member_sends_the_whole_context() {
        let mut state = continuation(
            r#"{"model":"m","temperature":1,"input":[{"role":"user","content":"a"}]}"#,
            "resp_1",
            r#"[]"#,
        );
        let request = build_cached_websocket_request_body(
            Some(&mut state),
            &body(
                r#"{"model":"m","temperature":2,"input":[{"role":"user","content":"a"},{"role":"user","content":"b"}]}"#,
            ),
        );
        assert!(request.get("previous_response_id").is_none());
        assert_eq!(
            request
                .get("input")
                .and_then(JsonValue::as_array)
                .map(<[JsonValue]>::len),
            Some(2)
        );
    }

    #[test]
    fn an_input_that_does_not_extend_the_prefix_sends_the_whole_context() {
        let mut state = continuation(
            r#"{"model":"m","input":[{"role":"user","content":"a"}]}"#,
            "resp_1",
            r#"[]"#,
        );
        let request = build_cached_websocket_request_body(
            Some(&mut state),
            &body(r#"{"model":"m","input":[{"role":"user","content":"different"}]}"#),
        );
        assert!(request.get("previous_response_id").is_none());
    }

    #[test]
    fn an_empty_delta_with_a_response_id_is_still_a_continuation() {
        // `!delta` is false for `[]`, so the original sends the id with an empty input.
        let mut state = continuation(r#"{"model":"m","input":[]}"#, "resp_1", r#"[]"#);
        let request = build_cached_websocket_request_body(
            Some(&mut state),
            &body(r#"{"model":"m","input":[]}"#),
        );
        assert_eq!(
            request
                .get("previous_response_id")
                .and_then(JsonValue::as_str),
            Some("resp_1")
        );
        assert_eq!(
            request
                .get("input")
                .and_then(JsonValue::as_array)
                .map(<[JsonValue]>::len),
            Some(0)
        );
    }

    #[test]
    fn a_close_frame_reports_its_code_and_reason() {
        let error = close_error(Some(1009), None);
        assert_eq!(error.message(), "WebSocket closed 1009 message too big");
        let error = close_error(Some(1000), Some("done"));
        assert_eq!(error.message(), "WebSocket closed 1000 done");
        let error = close_error(None, None);
        assert_eq!(error.message(), "WebSocket closed");
        assert!(!error.is_non_transport());
    }

    #[test]
    fn the_cached_context_covers_auto_and_the_cached_transport() {
        assert!(uses_cached_context(dpi_ai_core::Transport::Auto));
        assert!(uses_cached_context(dpi_ai_core::Transport::WebsocketCached));
        assert!(!uses_cached_context(dpi_ai_core::Transport::Websocket));
        assert!(!uses_cached_context(dpi_ai_core::Transport::Sse));
    }

    /// The session cleanup closes a cached socket: the registration `acquire_websocket` makes is the
    /// same `registerSessionResourceCleanup(closeOpenAICodexWebSocketSessions)` the original makes.
    #[tokio::test]
    async fn the_session_cleanup_closes_a_cached_socket() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct FakeSocket {
            closed: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl WebSocketConnection for FakeSocket {
            async fn send_text(&self, _text: &str) -> Result<(), CodexError> {
                Ok(())
            }
            async fn next_text(&self) -> Option<Result<String, CodexError>> {
                None
            }
            async fn close(&self, _code: u16, _reason: &str) {
                self.closed.fetch_add(1, Ordering::SeqCst);
            }
            fn ready_state(&self) -> Option<i64> {
                Some(1)
            }
        }

        struct FakeTransport {
            closed: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl WebSocketTransport for FakeTransport {
            async fn connect(
                &self,
                _request: WebSocketConnectRequest,
            ) -> Result<Arc<dyn WebSocketConnection>, CodexError> {
                Ok(Arc::new(FakeSocket {
                    closed: Arc::clone(&self.closed),
                }))
            }
        }

        let closed = Arc::new(AtomicUsize::new(0));
        let transport = FakeTransport {
            closed: Arc::clone(&closed),
        };
        let session = "codex-cleanup-wiring-test";
        let acquired = acquire_websocket(
            &transport,
            WebSocketConnectRequest {
                url: "wss://example.invalid".to_string(),
                headers: dpi_ai_core::json::OrderedMap::new(),
                connect_timeout_ms: None,
                cancel: None,
            },
            Some(session),
            "account",
            0.0,
        )
        .await
        .expect("acquires");
        acquired.release(true, Some(session), "account").await;
        // `registerSessionResourceCleanup(closeOpenAICodexWebSocketSessions)`: the same registration
        // `acquire_websocket` makes. Registering here keeps the test independent of other tests that
        // clear the process-wide registry.
        let _ = crate::session_resources::register_session_resource_cleanup(
            close_openai_codex_websocket_sessions,
        );
        crate::session_resources::cleanup_session_resources(Some(session)).expect("clean");
        for _ in 0..100 {
            if closed.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(
            closed.load(Ordering::SeqCst) > 0,
            "the cached socket is closed"
        );
    }
}
