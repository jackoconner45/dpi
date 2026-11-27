// The transport-neutral MCP client: initialization, request correlation, notifications,
// cancellation and the protocol-level helpers, from `packages/mcp/src/client.ts`.
//
// A request is a promise in the original and a oneshot channel here, and the client's mutable state
// lives behind one `Arc`, because the transport calls back into it from a listener on another task
// while a caller is awaiting a different method.
//
// Two behaviours are easy to get subtly wrong and are called out where they happen:
//
//   * `initialize` may not be cancelled (the spec forbids it), so a timeout or abort rejects the
//     caller *without* sending `notifications/cancelled` for it. Every other request does.
//   * A progress notification for a request re-arms its timeout, which is why the deadline lives in
//     shared state and a supervisor task waits on a wake-up rather than sleeping once.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value};

use crate::abort::{AbortController, AbortSignal};
use crate::error::McpError;
use crate::js_json::Json;
use crate::protocol::content::{TextResourceContents, parse_content_blocks};
use crate::protocol::jsonrpc::{
    JsonRpcId, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, codes, is_json_rpc_id,
    normalize_own_request_id,
};
use crate::protocol::types::{
    CallToolResult, ClientCapabilities, Implementation, InitializeParams, InitializeResult,
    LATEST_PROTOCOL_VERSION, ListResourceTemplatesResult, ListResourcesResult,
    ProgressNotification, ReadResourceResult, Resource, ResourceContents, ResourceTemplate, Root,
    ServerCapabilities, Tool, is_supported_protocol_version, validate_initialize_result,
};
use crate::transports::transport::{McpTransport, McpTransportSendOptions};

const DEFAULT_REQUEST_TIMEOUT_MS: f64 = 30_000.0;
const MAX_LIST_PAGES: usize = 1_000;

/// Where a client is in its lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientState {
    Idle,
    Connecting,
    Connected,
    Closed,
}

impl ClientState {
    /// The state's name, as the original's error messages spell it.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Closed => "closed",
        }
    }
}

/// A listener for server notifications of one method.
/// A notification's params, in the order the server wrote them. [`Json`] rather than `Value`
/// because `Value`'s map is sorted: a listener that re-serialises (`notifications/progress` carries
/// `progress` before `progressToken`) would otherwise reorder the server's own fields.
pub type NotificationListener = Arc<dyn Fn(Option<&Json>) + Send + Sync>;
/// A listener for a request's progress notifications.
pub type ProgressListener = Arc<dyn Fn(&ProgressNotification) + Send + Sync>;
/// What a client reports as its `roots`, asked fresh on every `roots/list`.
pub type RootsProvider = Arc<dyn Fn() -> Result<Vec<Root>, McpError> + Send + Sync>;
/// A listener for transport and client errors.
pub type ErrorListener = Arc<dyn Fn(&McpError) + Send + Sync>;
/// A listener fired once when the connection closes.
pub type CloseListener = Arc<dyn Fn() + Send + Sync>;

/// A handler the client runs for a request a server sends it (`ping`, `roots/list`, or one a caller
/// registers).
#[async_trait::async_trait]
pub trait RequestHandler: Send + Sync {
    /// Answer the request. An `McpError::Protocol` becomes that error object; any other error becomes
    /// `internalError` with its message, as the original does.
    ///
    /// The answer is ordered JSON because its field order is what the server reads: build it with
    /// [`Json::object`], or wrap a value with [`Json::from_value`] when the order does not matter.
    async fn handle(&self, params: Option<&Value>, signal: AbortSignal) -> Result<Json, McpError>;
}

/// The client's own options, beyond the implementation it identifies as.
pub struct McpClientOptions {
    pub name: String,
    pub version: String,
    pub title: Option<String>,
    pub capabilities: ClientCapabilities,
    pub protocol_version: Option<&'static str>,
    pub request_timeout_ms: Option<f64>,
    /// The roots offered to servers. A closure rather than a list, so a caller can report the current
    /// workspace on every `roots/list`, as the original's function form allows.
    pub roots: Option<RootsProvider>,
}

impl McpClientOptions {
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            title: None,
            capabilities: ClientCapabilities::new(),
            protocol_version: None,
            request_timeout_ms: None,
            roots: None,
        }
    }
}

/// Per-request options.
#[derive(Clone, Default)]
pub struct McpRequestOptions {
    pub signal: Option<AbortSignal>,
    pub timeout_ms: Option<f64>,
    pub on_progress: Option<ProgressListener>,
}

/// What a pending request is waiting on.
struct Pending {
    sender: Mutex<Option<tokio::sync::oneshot::Sender<Result<Value, McpError>>>>,
    /// The deadline, re-armed by a progress notification. `None` means no timeout.
    deadline: Mutex<Option<tokio::time::Instant>>,
    timeout_ms: f64,
    progress_token: Option<JsonRpcId>,
    on_progress: Option<ProgressListener>,
    /// Aborted when the request settles, so the transport does not dispatch (or retry) it afterwards.
    send_abort: AbortController,
    cancellable: bool,
    settled: AtomicBool,
    /// Wakes the supervisor when the deadline moves or the request settles.
    wake: tokio::sync::Notify,
}

impl Pending {
    fn settle(&self, outcome: Result<Value, McpError>) {
        if self.settled.swap(true, Ordering::SeqCst) {
            return;
        }
        self.send_abort.abort("settled");
        if let Some(sender) = self
            .sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = sender.send(outcome);
        }
        self.wake.notify_one();
    }

    fn arm(&self) {
        if !self.timeout_ms.is_finite() || self.timeout_ms <= 0.0 {
            return;
        }
        let duration = Duration::from_secs_f64(self.timeout_ms / 1000.0);
        *self
            .deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(tokio::time::Instant::now() + duration);
        self.wake.notify_one();
    }

    fn deadline(&self) -> Option<tokio::time::Instant> {
        *self
            .deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The client. Cheap to clone; every clone shares one connection.
#[derive(Clone)]
pub struct McpClient {
    inner: Arc<Inner>,
}

struct Inner {
    options: McpClientOptions,
    state: Mutex<ClientState>,
    transport: Mutex<Option<Arc<dyn McpTransport>>>,
    next_request_id: AtomicU64,
    server_info: Mutex<Option<Implementation>>,
    server_capabilities: Mutex<Option<ServerCapabilities>>,
    instructions: Mutex<Option<String>>,
    protocol_version: Mutex<Option<String>>,
    pending: Mutex<HashMap<JsonRpcId, Arc<Pending>>>,
    progress_requests: Mutex<HashMap<JsonRpcId, JsonRpcId>>,
    incoming: Mutex<HashMap<JsonRpcId, AbortController>>,
    request_handlers: Mutex<HashMap<String, Arc<dyn RequestHandler>>>,
    notification_listeners: Mutex<HashMap<String, Vec<(u64, NotificationListener)>>>,
    error_listeners: Mutex<Vec<(u64, ErrorListener)>>,
    close_listeners: Mutex<Vec<(u64, CloseListener)>>,
    disposers: Mutex<Vec<crate::transports::transport::ListenerGuard>>,
    close_notified: AtomicBool,
    next_listener_id: AtomicU64,
}

impl McpClient {
    /// A client that identifies as `name`/`version`. It connects with [`McpClient::connect`].
    pub fn new(options: McpClientOptions) -> Self {
        let inner = Arc::new(Inner {
            options,
            state: Mutex::new(ClientState::Idle),
            transport: Mutex::new(None),
            next_request_id: AtomicU64::new(1),
            server_info: Mutex::new(None),
            server_capabilities: Mutex::new(None),
            instructions: Mutex::new(None),
            protocol_version: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            progress_requests: Mutex::new(HashMap::new()),
            incoming: Mutex::new(HashMap::new()),
            request_handlers: Mutex::new(HashMap::new()),
            notification_listeners: Mutex::new(HashMap::new()),
            error_listeners: Mutex::new(Vec::new()),
            close_listeners: Mutex::new(Vec::new()),
            disposers: Mutex::new(Vec::new()),
            close_notified: AtomicBool::new(false),
            next_listener_id: AtomicU64::new(1),
        });
        inner
            .request_handlers
            .lock()
            .expect("handlers")
            .insert("ping".into(), Arc::new(PingHandler));
        if let Some(roots) = &inner.options.roots {
            inner.request_handlers.lock().expect("handlers").insert(
                "roots/list".into(),
                Arc::new(RootsHandler {
                    roots: Arc::clone(roots),
                }),
            );
        }
        Self { inner }
    }

    pub fn connection_state(&self) -> ClientState {
        *self.inner.state.lock().expect("state")
    }

    pub fn server_info(&self) -> Option<Implementation> {
        self.inner.server_info.lock().expect("server info").clone()
    }

    pub fn server_capabilities(&self) -> Option<ServerCapabilities> {
        self.inner
            .server_capabilities
            .lock()
            .expect("capabilities")
            .clone()
    }

    pub fn instructions(&self) -> Option<String> {
        self.inner
            .instructions
            .lock()
            .expect("instructions")
            .clone()
    }

    pub fn protocol_version(&self) -> Option<String> {
        self.inner
            .protocol_version
            .lock()
            .expect("protocol version")
            .clone()
    }

    /// Start the transport and run the `initialize` handshake.
    ///
    /// On any failure the client closes, so `connection_state()` is `closed` afterwards, as the
    /// original's `connect` does before rethrowing.
    pub async fn connect(
        &self,
        transport: Arc<dyn McpTransport>,
    ) -> Result<InitializeResult, McpError> {
        if self.connection_state() != ClientState::Idle {
            return Err(McpError::transport(format!(
                "Cannot connect MCP client in {} state",
                self.connection_state().as_str()
            )));
        }
        *self.inner.state.lock().expect("state") = ClientState::Connecting;
        *self.inner.transport.lock().expect("transport") = Some(Arc::clone(&transport));

        // Listeners are installed before `start`, so a transport that emits during startup is heard.
        let mut disposers = Vec::with_capacity(3);
        {
            let client = self.clone();
            disposers.push(transport.on_message(Arc::new(move |message| {
                client.handle_message(message);
            })));
        }
        {
            let client = self.clone();
            disposers.push(transport.on_error(Arc::new(move |error| {
                client.emit_error(error.clone());
            })));
        }
        {
            let client = self.clone();
            disposers.push(transport.on_close(Arc::new(move || {
                client.handle_transport_close();
            })));
        }
        *self.inner.disposers.lock().expect("disposers") = disposers;

        let result = self.run_handshake(&transport).await;
        match result {
            Ok(initialized) => Ok(initialized),
            Err(error) => {
                let _ = self.close().await;
                Err(error)
            }
        }
    }

    async fn run_handshake(
        &self,
        transport: &Arc<dyn McpTransport>,
    ) -> Result<InitializeResult, McpError> {
        transport.start().await?;
        let mut capabilities = self.inner.options.capabilities.clone();
        if self.inner.options.roots.is_some() && !capabilities.has_roots() {
            capabilities.set_roots(None);
        }
        let mut client_info = Map::new();
        client_info.insert("name".into(), self.inner.options.name.clone().into());
        client_info.insert("version".into(), self.inner.options.version.clone().into());
        if let Some(title) = &self.inner.options.title {
            client_info.insert("title".into(), title.clone().into());
        }
        let params = InitializeParams {
            protocol_version: self
                .inner
                .options
                .protocol_version
                .unwrap_or(LATEST_PROTOCOL_VERSION)
                .to_string(),
            capabilities,
            client_info: Implementation {
                name: self.inner.options.name.clone(),
                version: self.inner.options.version.clone(),
                title: self.inner.options.title.clone(),
            },
        };
        let params_value = initialize_params_json(&params);
        let value = self
            .request_internal(
                "initialize",
                Some(params_value),
                &McpRequestOptions::default(),
                true,
            )
            .await?;
        let initialized = validate_initialize_result(&value)?;
        if !is_supported_protocol_version(&initialized.protocol_version) {
            return Err(McpError::transport(format!(
                "MCP server selected unsupported protocol version {}",
                initialized.protocol_version
            )));
        }
        *self.inner.protocol_version.lock().expect("version") =
            Some(initialized.protocol_version.clone());
        *self.inner.server_info.lock().expect("server info") =
            Some(initialized.server_info.clone());
        *self.inner.server_capabilities.lock().expect("capabilities") =
            Some(initialized.capabilities.clone());
        *self.inner.instructions.lock().expect("instructions") = initialized.instructions.clone();
        transport.set_protocol_version(&initialized.protocol_version);
        self.notify_internal("notifications/initialized", None, true)
            .await?;
        *self.inner.state.lock().expect("state") = ClientState::Connected;
        Ok(initialized)
    }

    /// Send a request and wait for its result. `params` is sent in the order it was built:
    /// [`Json::object`] keeps the caller's field order, which is what a server sees on the wire.
    pub async fn request(
        &self,
        method: &str,
        params: Option<Json>,
        options: &McpRequestOptions,
    ) -> Result<Value, McpError> {
        self.request_internal(method, params, options, false).await
    }

    /// Send a notification.
    pub async fn notify(&self, method: &str, params: Option<Json>) -> Result<(), McpError> {
        self.notify_internal(method, params, false).await
    }

    /// Replace the handler for a request method. The returned guard restores the previous handler
    /// when dropped, if it is still the one installed.
    pub fn set_request_handler(
        &self,
        method: &str,
        handler: Arc<dyn RequestHandler>,
    ) -> HandlerGuard {
        let previous = self
            .inner
            .request_handlers
            .lock()
            .expect("handlers")
            .insert(method.to_string(), Arc::clone(&handler));
        HandlerGuard {
            client: self.clone(),
            method: method.to_string(),
            handler,
            previous,
        }
    }

    /// Listen for server notifications of `method`. The returned guard unsubscribes when dropped.
    pub fn on_notification(&self, method: &str, listener: NotificationListener) -> CallbackGuard {
        let id = self.inner.next_listener_id.fetch_add(1, Ordering::SeqCst);
        self.inner
            .notification_listeners
            .lock()
            .expect("listeners")
            .entry(method.to_string())
            .or_default()
            .push((id, listener));
        CallbackGuard::new(Box::new({
            let inner = Arc::downgrade(&self.inner);
            let method = method.to_string();
            move || {
                if let Some(inner) = inner.upgrade() {
                    let mut listeners = inner.notification_listeners.lock().expect("listeners");
                    if let Some(entries) = listeners.get_mut(&method) {
                        entries.retain(|(key, _)| *key != id);
                        if entries.is_empty() {
                            listeners.remove(&method);
                        }
                    }
                }
            }
        }))
    }

    /// Listen for client and transport errors.
    pub fn on_error(&self, listener: ErrorListener) -> CallbackGuard {
        let id = self.inner.next_listener_id.fetch_add(1, Ordering::SeqCst);
        self.inner
            .error_listeners
            .lock()
            .expect("listeners")
            .push((id, listener));
        CallbackGuard::new(Box::new({
            let inner = Arc::downgrade(&self.inner);
            move || {
                if let Some(inner) = inner.upgrade() {
                    inner
                        .error_listeners
                        .lock()
                        .expect("listeners")
                        .retain(|(key, _)| *key != id);
                }
            }
        }))
    }

    /// Called once when the connection closes, whether the transport dropped or `close()` was called.
    pub fn on_close(&self, listener: CloseListener) -> CallbackGuard {
        let id = self.inner.next_listener_id.fetch_add(1, Ordering::SeqCst);
        self.inner
            .close_listeners
            .lock()
            .expect("listeners")
            .push((id, listener));
        CallbackGuard::new(Box::new({
            let inner = Arc::downgrade(&self.inner);
            move || {
                if let Some(inner) = inner.upgrade() {
                    inner
                        .close_listeners
                        .lock()
                        .expect("listeners")
                        .retain(|(key, _)| *key != id);
                }
            }
        }))
    }

    pub async fn ping(&self, options: &McpRequestOptions) -> Result<(), McpError> {
        self.request("ping", None, options).await.map(|_| ())
    }

    /// Send a request whose parameters are a plain JSON value. The value's object fields are written
    /// in this workspace's sorted order, so a caller that needs a specific wire order builds a
    /// [`Json::object`] and uses [`McpClient::request`].
    pub async fn request_value(
        &self,
        method: &str,
        params: Option<Value>,
        options: &McpRequestOptions,
    ) -> Result<Value, McpError> {
        let params = params.map(|value| Json::from_value(&value));
        self.request_internal(method, params, options, false).await
    }

    /// Every tool, following `nextCursor` through all pages.
    pub async fn list_tools(&self, options: &McpRequestOptions) -> Result<Vec<Tool>, McpError> {
        let items = self
            .list_all("tools/list", "tools", is_tool, options)
            .await?;
        Ok(items.into_iter().map(Tool).collect())
    }

    /// Every resource, following `nextCursor` through all pages.
    pub async fn list_resources(
        &self,
        options: &McpRequestOptions,
    ) -> Result<Vec<Resource>, McpError> {
        let items = self
            .list_all("resources/list", "resources", is_resource, options)
            .await?;
        Ok(items.into_iter().map(to_resource).collect())
    }

    /// One page of resources, starting at `cursor`.
    pub async fn list_resources_page(
        &self,
        cursor: Option<&str>,
        options: &McpRequestOptions,
    ) -> Result<ListResourcesResult, McpError> {
        let page = self
            .list_page("resources/list", "resources", is_resource, cursor, options)
            .await?;
        Ok(ListResourcesResult {
            resources: page.items.into_iter().map(to_resource).collect(),
            next_cursor: page.next_cursor,
        })
    }

    /// Every resource template, following `nextCursor` through all pages.
    pub async fn list_resource_templates(
        &self,
        options: &McpRequestOptions,
    ) -> Result<Vec<ResourceTemplate>, McpError> {
        let items = self
            .list_all(
                "resources/templates/list",
                "resourceTemplates",
                is_resource_template,
                options,
            )
            .await?;
        Ok(items.into_iter().map(to_resource_template).collect())
    }

    /// One page of resource templates, starting at `cursor`.
    pub async fn list_resource_templates_page(
        &self,
        cursor: Option<&str>,
        options: &McpRequestOptions,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        let page = self
            .list_page(
                "resources/templates/list",
                "resourceTemplates",
                is_resource_template,
                cursor,
                options,
            )
            .await?;
        Ok(ListResourceTemplatesResult {
            resource_templates: page.items.into_iter().map(to_resource_template).collect(),
            next_cursor: page.next_cursor,
        })
    }

    /// Read one resource.
    pub async fn read_resource(
        &self,
        uri: &str,
        options: &McpRequestOptions,
    ) -> Result<ReadResourceResult, McpError> {
        let params = Json::object([("uri", Json::string(uri))]);
        let value = self
            .request("resources/read", Some(params), options)
            .await?;
        validate_read_resource_result(&value)
    }

    /// Call one tool.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Option<Map<String, Value>>,
        options: &McpRequestOptions,
    ) -> Result<CallToolResult, McpError> {
        let mut fields = vec![("name".to_string(), Json::string(name))];
        if let Some(arguments) = arguments {
            fields.push((
                "arguments".to_string(),
                Json::from_value(&Value::Object(arguments)),
            ));
        }
        let value = self
            .request("tools/call", Some(Json::Object(fields)), options)
            .await?;
        validate_call_tool_result(&value)
    }

    async fn list_page(
        &self,
        method: &str,
        key: &str,
        is_item: fn(&Map<String, Value>) -> bool,
        cursor: Option<&str>,
        options: &McpRequestOptions,
    ) -> Result<ListPage, McpError> {
        let params = cursor.map(|cursor| Json::object([("cursor", Json::string(cursor))]));
        let value = self.request(method, params, options).await?;
        validate_list_page(method, key, &value, is_item)
    }

    /// Every item of a paginated list method.
    async fn list_all(
        &self,
        method: &str,
        key: &str,
        is_item: fn(&Map<String, Value>) -> bool,
        options: &McpRequestOptions,
    ) -> Result<Vec<Map<String, Value>>, McpError> {
        let mut items = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let page = self
                .list_page(method, key, is_item, cursor.as_deref(), options)
                .await?;
            items.extend(page.items);
            let Some(next) = page.next_cursor else {
                return Ok(items);
            };
            if !seen.insert(next.clone()) {
                return Err(McpError::transport(format!(
                    "MCP {method} returned duplicate cursor: {next}"
                )));
            }
            cursor = Some(next);
        }
        Err(McpError::transport(format!(
            "MCP {method} exceeded {MAX_LIST_PAGES} pages"
        )))
    }

    /// Close the connection. Idempotent.
    pub async fn close(&self) -> Result<(), McpError> {
        let transport = self.inner.transport.lock().expect("transport").take();
        let disposers = std::mem::take(&mut *self.inner.disposers.lock().expect("disposers"));
        drop(disposers);
        self.mark_closed(McpError::connection_closed());
        match transport {
            Some(transport) => transport.close().await,
            None => Ok(()),
        }
    }

    async fn request_internal(
        &self,
        method: &str,
        params: Option<Json>,
        options: &McpRequestOptions,
        allow_connecting: bool,
    ) -> Result<Value, McpError> {
        let transport = self.require_transport(allow_connecting)?;
        if options.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return Err(McpError::aborted());
        }
        let id = JsonRpcId::from(self.inner.next_request_id.fetch_add(1, Ordering::SeqCst));
        let progress_token = options.on_progress.as_ref().map(|_| id.clone());
        let request_params = match &progress_token {
            None => params,
            Some(token) => {
                // An existing `_meta` object is extended, not replaced, and every other field keeps
                // its position, which is what the original's `{...params, _meta}` does.
                let mut fields = match params {
                    Some(Json::Object(fields)) => fields,
                    _ => Vec::new(),
                };
                let mut meta = match fields.iter().position(|(name, _)| name == "_meta") {
                    Some(index) => match fields.remove(index).1 {
                        Json::Object(meta) => meta,
                        _ => Vec::new(),
                    },
                    None => Vec::new(),
                };
                meta.push(("progressToken".to_string(), token.to_json()));
                fields.push(("_meta".to_string(), Json::Object(meta)));
                Some(Json::Object(fields))
            }
        };
        let message = JsonRpcMessage::Request(JsonRpcRequest {
            id: id.clone(),
            method: method.to_string(),
            params: request_params,
        });

        let (sender, receiver) = tokio::sync::oneshot::channel();
        let cancellable = method != "initialize";
        let pending = Arc::new(Pending {
            sender: Mutex::new(Some(sender)),
            deadline: Mutex::new(None),
            timeout_ms: options
                .timeout_ms
                .or(self.inner.options.request_timeout_ms)
                .unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS),
            progress_token: progress_token.clone(),
            on_progress: options.on_progress.clone(),
            send_abort: AbortController::new(),
            cancellable,
            settled: AtomicBool::new(false),
            wake: tokio::sync::Notify::new(),
        });
        self.inner
            .pending
            .lock()
            .expect("pending")
            .insert(id.clone(), Arc::clone(&pending));
        if let Some(token) = &progress_token {
            self.inner
                .progress_requests
                .lock()
                .expect("progress")
                .insert(token.clone(), id.clone());
        }
        pending.arm();
        self.spawn_supervisor(&id, &pending, options.signal.clone());

        let send_option = McpTransportSendOptions {
            signal: Some(pending.send_abort.signal()),
        };
        let client = self.clone();
        let id_for_send = id.clone();
        tokio::spawn(async move {
            if let Err(error) = transport.send(message, send_option).await {
                client.cancel_pending(&id_for_send, error, false, None);
            }
        });
        match receiver.await {
            Ok(outcome) => outcome,
            // The pending entry was dropped without settling, which close() cannot do; treat it as
            // the closed connection it is.
            Err(_) => Err(McpError::connection_closed()),
        }
    }

    /// Wait for a request's deadline, a renewal, or the caller's cancellation, and settle it.
    fn spawn_supervisor(
        &self,
        id: &JsonRpcId,
        pending: &Arc<Pending>,
        signal: Option<AbortSignal>,
    ) {
        let inner = Arc::downgrade(&self.inner);
        let id = id.clone();
        let pending = Arc::clone(pending);
        tokio::spawn(async move {
            loop {
                if pending.settled.load(Ordering::SeqCst) {
                    return;
                }
                let deadline = pending.deadline();
                let sleep = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        // No deadline: wait for the wake-up instead of never resolving.
                        None => std::future::pending().await,
                    }
                };
                let aborted = async {
                    match &signal {
                        Some(signal) => signal.cancelled().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    () = sleep => {
                        let Some(inner) = inner.upgrade() else { return };
                        let Some(pending) = inner.pending.lock().expect("pending").get(&id).cloned() else { return };
                        let client = McpClient { inner: Arc::clone(&inner) };
                        client.cancel_pending(
                            &id,
                            McpError::Timeout { timeout_ms: pending.timeout_ms },
                            pending.cancellable,
                            Some("Request timed out".to_string()),
                        );
                        return;
                    }
                    () = aborted => {
                        let Some(inner) = inner.upgrade() else { return };
                        let Some(pending) = inner.pending.lock().expect("pending").get(&id).cloned() else { return };
                        let reason = signal
                            .as_ref()
                            .and_then(AbortSignal::reason)
                            .unwrap_or_else(|| "Aborted".to_string());
                        let client = McpClient { inner: Arc::clone(&inner) };
                        client.cancel_pending(
                            &id,
                            McpError::aborted(),
                            pending.cancellable,
                            Some(reason),
                        );
                        return;
                    }
                    () = pending.wake.notified() => {}
                }
            }
        });
    }

    async fn notify_internal(
        &self,
        method: &str,
        params: Option<Json>,
        allow_connecting: bool,
    ) -> Result<(), McpError> {
        let transport = self.require_transport(allow_connecting)?;
        transport
            .send(
                JsonRpcMessage::Notification(JsonRpcNotification {
                    method: method.to_string(),
                    params,
                }),
                McpTransportSendOptions::default(),
            )
            .await
    }

    fn require_transport(&self, allow_connecting: bool) -> Result<Arc<dyn McpTransport>, McpError> {
        let state = self.connection_state();
        let transport = self.inner.transport.lock().expect("transport").clone();
        match transport {
            Some(transport)
                if state == ClientState::Connected
                    || (allow_connecting && state == ClientState::Connecting) =>
            {
                Ok(transport)
            }
            _ => Err(McpError::connection_closed_with(format!(
                "MCP client is {}",
                state.as_str()
            ))),
        }
    }

    fn handle_message(&self, message: &JsonRpcMessage) {
        match message {
            JsonRpcMessage::Response(response) => self.handle_response(response),
            JsonRpcMessage::Request(request) => {
                let client = self.clone();
                let request = request.clone();
                tokio::spawn(async move {
                    client.handle_request(request).await;
                });
            }
            JsonRpcMessage::Notification(notification) => {
                self.handle_notification(&notification.method, notification.params.as_ref());
            }
        }
    }

    fn handle_response(&self, response: &crate::protocol::jsonrpc::JsonRpcResponse) {
        let id = normalize_own_request_id(response.id());
        let pending = self
            .inner
            .pending
            .lock()
            .expect("pending")
            .get(&id)
            .cloned();
        let Some(pending) = pending else {
            self.emit_error(McpError::transport(format!(
                "Received response for unknown MCP request {}",
                response.id().display()
            )));
            return;
        };
        self.remove_pending(&id, &pending);
        match response {
            crate::protocol::jsonrpc::JsonRpcResponse::Success(success) => {
                pending.settle(Ok(success.result.to_value()));
            }
            crate::protocol::jsonrpc::JsonRpcResponse::Error(error) => {
                pending.settle(Err(McpError::Protocol {
                    code: error.error.code,
                    message: error.error.message.clone(),
                    data: error.error.data.clone(),
                }));
            }
        }
    }

    async fn handle_request(&self, message: JsonRpcRequest) {
        let Some(transport) = self.inner.transport.lock().expect("transport").clone() else {
            return;
        };
        let handler = self
            .inner
            .request_handlers
            .lock()
            .expect("handlers")
            .get(&message.method)
            .cloned();
        let Some(handler) = handler else {
            let error = McpError::transport(format!("Method not found: {}", message.method));
            if let Err(send_error) = transport
                .send(
                    JsonRpcMessage::Response(crate::protocol::jsonrpc::JsonRpcResponse::Error(
                        crate::protocol::jsonrpc::JsonRpcErrorResponse {
                            id: message.id.clone(),
                            error: crate::protocol::jsonrpc::JsonRpcErrorObject {
                                code: codes::METHOD_NOT_FOUND,
                                message: format!("Method not found: {}", message.method),
                                data: None,
                            },
                        },
                    )),
                    McpTransportSendOptions::default(),
                )
                .await
            {
                self.emit_error(send_error);
            }
            drop(error);
            return;
        };
        let controller = AbortController::new();
        self.inner
            .incoming
            .lock()
            .expect("incoming")
            .insert(message.id.clone(), controller.clone());
        let params = message.params.as_ref().map(Json::to_value);
        let outcome = handler.handle(params.as_ref(), controller.signal()).await;
        let response = match outcome {
            Ok(result) => {
                JsonRpcMessage::Response(crate::protocol::jsonrpc::JsonRpcResponse::Success(
                    crate::protocol::jsonrpc::JsonRpcSuccessResponse {
                        id: message.id.clone(),
                        result,
                    },
                ))
            }
            Err(error) => {
                let object = match &error {
                    McpError::Protocol {
                        code,
                        message,
                        data,
                    } => crate::protocol::jsonrpc::JsonRpcErrorObject {
                        code: *code,
                        message: message.clone(),
                        data: data.clone(),
                    },
                    other => crate::protocol::jsonrpc::JsonRpcErrorObject {
                        code: codes::INTERNAL_ERROR,
                        message: other.to_string(),
                        data: None,
                    },
                };
                JsonRpcMessage::Response(crate::protocol::jsonrpc::JsonRpcResponse::Error(
                    crate::protocol::jsonrpc::JsonRpcErrorResponse {
                        id: message.id.clone(),
                        error: object,
                    },
                ))
            }
        };
        if let Err(error) = transport
            .send(response, McpTransportSendOptions::default())
            .await
        {
            self.emit_error(error);
        }
        self.inner
            .incoming
            .lock()
            .expect("incoming")
            .remove(&message.id);
    }

    fn handle_notification(&self, method: &str, params: Option<&Json>) {
        // Both handlers only read fields, so a sorted map is fine for them; the listener below gets
        // the ordered form.
        let sorted = params.map(Json::to_value);
        if method == "notifications/progress" {
            self.handle_progress(sorted.as_ref());
        } else if method == "notifications/cancelled" {
            self.handle_cancelled(sorted.as_ref());
        }
        let listeners = self
            .inner
            .notification_listeners
            .lock()
            .expect("listeners")
            .get(method)
            .cloned()
            .unwrap_or_default();
        for (_, listener) in listeners {
            listener(params);
        }
    }

    fn handle_progress(&self, params: Option<&Value>) {
        let Some(params) = params.and_then(Value::as_object) else {
            return;
        };
        let Some(token) = params
            .get("progressToken")
            .filter(|value| is_json_rpc_id(value))
        else {
            return;
        };
        if !params.get("progress").is_some_and(Value::is_number) {
            return;
        }
        let token = match token {
            Value::String(text) => JsonRpcId::String(text.clone()),
            Value::Number(number) => JsonRpcId::Number(Value::Number(number.clone())),
            _ => return,
        };
        let request_id = self
            .inner
            .progress_requests
            .lock()
            .expect("progress")
            .get(&normalize_own_request_id(&token))
            .cloned();
        let Some(request_id) = request_id else {
            return;
        };
        let pending = self
            .inner
            .pending
            .lock()
            .expect("pending")
            .get(&request_id)
            .cloned();
        let Some(pending) = pending else {
            return;
        };
        // A progress notification is the server saying "still working", so the clock restarts.
        pending.arm();
        if let Some(on_progress) = &pending.on_progress {
            if let Some(progress) = ProgressNotification::from_value(&Value::Object(params.clone()))
            {
                on_progress(&progress);
            }
        }
    }

    fn handle_cancelled(&self, params: Option<&Value>) {
        let Some(params) = params.and_then(Value::as_object) else {
            return;
        };
        let Some(request_id) = params
            .get("requestId")
            .filter(|value| is_json_rpc_id(value))
        else {
            return;
        };
        let id = match request_id {
            Value::String(text) => JsonRpcId::String(text.clone()),
            Value::Number(number) => JsonRpcId::Number(Value::Number(number.clone())),
            _ => return,
        };
        let controller = self
            .inner
            .incoming
            .lock()
            .expect("incoming")
            .get(&id)
            .cloned();
        if let Some(controller) = controller {
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("cancelled")
                .to_string();
            controller.abort(reason);
        }
    }

    /// Reject one pending request and, when `notify_server` is set, tell the server.
    fn cancel_pending(
        &self,
        id: &JsonRpcId,
        error: McpError,
        notify_server: bool,
        reason: Option<String>,
    ) {
        let pending = self.inner.pending.lock().expect("pending").get(id).cloned();
        let Some(pending) = pending else {
            return;
        };
        self.remove_pending(id, &pending);
        pending.settle(Err(error));
        if !notify_server {
            return;
        }
        let Some(transport) = self.inner.transport.lock().expect("transport").clone() else {
            return;
        };
        let mut fields = vec![("requestId".to_string(), id.to_json())];
        if let Some(reason) = reason.filter(|reason| !reason.is_empty()) {
            fields.push(("reason".to_string(), Json::String(reason)));
        }
        let message = JsonRpcMessage::Notification(JsonRpcNotification {
            method: "notifications/cancelled".into(),
            params: Some(Json::Object(fields)),
        });
        let client = self.clone();
        tokio::spawn(async move {
            if let Err(error) = transport
                .send(message, McpTransportSendOptions::default())
                .await
            {
                client.emit_error(error);
            }
        });
    }

    fn remove_pending(&self, id: &JsonRpcId, pending: &Arc<Pending>) {
        self.inner.pending.lock().expect("pending").remove(id);
        if let Some(token) = &pending.progress_token {
            self.inner
                .progress_requests
                .lock()
                .expect("progress")
                .remove(token);
        }
        pending.send_abort.abort("settled");
        pending.wake.notify_one();
    }

    fn reject_pending(&self, error: &McpError) {
        let entries: Vec<(JsonRpcId, Arc<Pending>)> = self
            .inner
            .pending
            .lock()
            .expect("pending")
            .iter()
            .map(|(id, pending)| (id.clone(), Arc::clone(pending)))
            .collect();
        for (id, pending) in entries {
            self.remove_pending(&id, &pending);
            pending.settle(Err(error.clone()));
        }
    }

    fn handle_transport_close(&self) {
        self.mark_closed(McpError::connection_closed());
    }

    /// Idempotent: rejects in-flight requests, aborts server requests we are serving, and flips the
    /// state. Close listeners fire once.
    fn mark_closed(&self, error: McpError) {
        *self.inner.state.lock().expect("state") = ClientState::Closed;
        self.reject_pending(&error);
        let incoming = std::mem::take(&mut *self.inner.incoming.lock().expect("incoming"));
        for (_, controller) in incoming {
            controller.abort(error.to_string());
        }
        if self.inner.close_notified.swap(true, Ordering::SeqCst) {
            return;
        }
        let listeners = self
            .inner
            .close_listeners
            .lock()
            .expect("listeners")
            .clone();
        for (_, listener) in listeners {
            listener();
        }
    }

    fn emit_error(&self, error: McpError) {
        let listeners = self
            .inner
            .error_listeners
            .lock()
            .expect("listeners")
            .clone();
        for (_, listener) in listeners {
            listener(&error);
        }
    }
}

/// Restores the previous handler for a method when dropped, if this handler is still installed.
pub struct HandlerGuard {
    client: McpClient,
    method: String,
    handler: Arc<dyn RequestHandler>,
    previous: Option<Arc<dyn RequestHandler>>,
}

impl Drop for HandlerGuard {
    fn drop(&mut self) {
        let mut handlers = self.client.inner.request_handlers.lock().expect("handlers");
        let still_ours = handlers
            .get(&self.method)
            .is_some_and(|current| Arc::ptr_eq(current, &self.handler));
        if !still_ours {
            return;
        }
        match self.previous.take() {
            Some(previous) => {
                handlers.insert(self.method.clone(), previous);
            }
            None => {
                handlers.remove(&self.method);
            }
        }
    }
}

/// The client's own `ping` handler: an empty result, which is all the spec asks for.
pub struct PingHandler;

#[async_trait::async_trait]
impl RequestHandler for PingHandler {
    async fn handle(
        &self,
        _params: Option<&Value>,
        _signal: AbortSignal,
    ) -> Result<Json, McpError> {
        Ok(Json::Object(Vec::new()))
    }
}

/// The client's `roots/list` handler: whatever the options' closure reports right now.
pub struct RootsHandler {
    roots: RootsProvider,
}

#[async_trait::async_trait]
impl RequestHandler for RootsHandler {
    async fn handle(
        &self,
        _params: Option<&Value>,
        _signal: AbortSignal,
    ) -> Result<Json, McpError> {
        let list = (self.roots)()?;
        // `uri` then `name`, which is the order the original's object literal writes.
        let items: Vec<Json> = list
            .iter()
            .map(|root| {
                let mut fields = vec![("uri".to_string(), Json::string(&root.uri))];
                if let Some(name) = &root.name {
                    fields.push(("name".to_string(), Json::string(name)));
                }
                Json::Object(fields)
            })
            .collect();
        Ok(Json::object([("roots", Json::Array(items))]))
    }
}

/// A [`RequestHandler`] from an async function, for callers that do not want to name a type.
pub struct FnRequestHandler<F>(pub F);

#[async_trait::async_trait]
impl<F> RequestHandler for FnRequestHandler<F>
where
    F: for<'a> Fn(
            Option<&'a Value>,
            AbortSignal,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Json, McpError>> + Send + 'a>,
        > + Send
        + Sync,
{
    async fn handle(&self, params: Option<&Value>, signal: AbortSignal) -> Result<Json, McpError> {
        (self.0)(params, signal).await
    }
}

/// `initialize` params in the original's key order (`protocolVersion`, `capabilities`, `clientInfo`),
/// with the capabilities and client info keeping the order they were declared in.
fn initialize_params_json(params: &InitializeParams) -> Json {
    let capabilities = Json::Object(
        params
            .capabilities
            .entries()
            .iter()
            .map(|(name, value)| (name.clone(), Json::from_value(value)))
            .collect(),
    );
    let mut client_info = vec![
        (
            "name".to_string(),
            Json::String(params.client_info.name.clone()),
        ),
        (
            "version".to_string(),
            Json::String(params.client_info.version.clone()),
        ),
    ];
    if let Some(title) = &params.client_info.title {
        client_info.push(("title".to_string(), Json::String(title.clone())));
    }
    Json::object([
        (
            "protocolVersion",
            Json::String(params.protocol_version.clone()),
        ),
        ("capabilities", capabilities),
        ("clientInfo", Json::Object(client_info)),
    ])
}

/// One validated page of a paginated list.
pub struct ListPage {
    pub items: Vec<Map<String, Value>>,
    pub next_cursor: Option<String>,
}

fn invalid(message: impl Into<String>) -> McpError {
    McpError::protocol(codes::INVALID_REQUEST, message)
}

fn is_tool(tool: &Map<String, Value>) -> bool {
    tool.get("name").is_some_and(Value::is_string)
        && tool.get("inputSchema").is_some_and(Value::is_object)
}

fn is_resource(resource: &Map<String, Value>) -> bool {
    resource.get("uri").is_some_and(Value::is_string)
        && match resource.get("name") {
            None => true,
            Some(name) => name.is_string(),
        }
}

fn is_resource_template(template: &Map<String, Value>) -> bool {
    template.get("uriTemplate").is_some_and(Value::is_string)
        && match template.get("name") {
            None => true,
            Some(name) => name.is_string(),
        }
}

fn to_resource(item: Map<String, Value>) -> Resource {
    let mut object = item;
    if !object.contains_key("name") {
        if let Some(uri) = object.get("uri").cloned() {
            object.insert("name".into(), uri);
        }
    }
    Resource(object)
}

fn to_resource_template(item: Map<String, Value>) -> ResourceTemplate {
    let mut object = item;
    if !object.contains_key("name") {
        if let Some(template) = object.get("uriTemplate").cloned() {
            object.insert("name".into(), template);
        }
    }
    ResourceTemplate(object)
}

/// One page of a paginated list: the items under `key`, each checked by `is_item`.
pub fn validate_list_page(
    method: &str,
    key: &str,
    value: &Value,
    is_item: fn(&Map<String, Value>) -> bool,
) -> Result<ListPage, McpError> {
    let Some(object) = value.as_object() else {
        return Err(invalid(format!("Invalid MCP {method} result")));
    };
    let Some(items) = object.get(key).and_then(Value::as_array) else {
        return Err(invalid(format!("Invalid MCP {method} result")));
    };
    let mut page_items = Vec::with_capacity(items.len());
    for item in items {
        let Some(item) = item.as_object() else {
            return Err(invalid(format!("Invalid entry in MCP {method} result")));
        };
        if !is_item(item) {
            return Err(invalid(format!("Invalid entry in MCP {method} result")));
        }
        page_items.push(item.clone());
    }
    // Some servers end pagination with `null` or `""` instead of omitting the cursor.
    let next_cursor = match object.get("nextCursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.is_empty() => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err(invalid(format!("Invalid MCP {method} cursor"))),
    };
    Ok(ListPage {
        items: page_items,
        next_cursor,
    })
}

/// `resources/read` results: every entry needs a `uri` and either `text` or `blob`.
pub fn validate_read_resource_result(value: &Value) -> Result<ReadResourceResult, McpError> {
    let Some(object) = value.as_object() else {
        return Err(invalid("Invalid MCP resources/read result"));
    };
    let Some(contents) = object.get("contents").and_then(Value::as_array) else {
        return Err(invalid("Invalid MCP resources/read result"));
    };
    let mut parsed = Vec::with_capacity(contents.len());
    for entry in contents {
        let Some(entry) = entry.as_object() else {
            return Err(invalid("Invalid contents in MCP resources/read result"));
        };
        let Some(uri) = entry.get("uri").and_then(Value::as_str) else {
            return Err(invalid("Invalid contents in MCP resources/read result"));
        };
        let mime_type = entry
            .get("mimeType")
            .and_then(Value::as_str)
            .map(str::to_string);
        // `"text" in contents` first, so a resource carrying both is text.
        if let Some(text) = entry.get("text").and_then(Value::as_str) {
            let mut extra = entry.clone();
            for key in ["uri", "mimeType", "text", "_meta"] {
                extra.remove(key);
            }
            parsed.push(ResourceContents::Text(TextResourceContents {
                uri: uri.to_string(),
                mime_type,
                text: text.to_string(),
                meta: entry.get("_meta").cloned(),
                extra,
            }));
            continue;
        }
        let Some(blob) = entry.get("blob").and_then(Value::as_str) else {
            return Err(invalid("Invalid contents in MCP resources/read result"));
        };
        let mut extra = entry.clone();
        for key in ["uri", "mimeType", "blob", "_meta"] {
            extra.remove(key);
        }
        parsed.push(ResourceContents::Blob {
            uri: uri.to_string(),
            mime_type,
            blob: blob.to_string(),
            extra,
        });
    }
    let mut extra = object.clone();
    extra.remove("contents");
    Ok(ReadResourceResult {
        contents: parsed,
        extra,
    })
}

/// `tools/call` results: `content` is optional (servers that only return `structuredContent` omit
/// it) but must be an array when present.
pub fn validate_call_tool_result(value: &Value) -> Result<CallToolResult, McpError> {
    let Some(object) = value.as_object() else {
        return Err(McpError::protocol(
            codes::INVALID_REQUEST,
            "Invalid MCP tools/call result",
        ));
    };
    let content = match object.get("content") {
        None => Vec::new(),
        Some(value) if value.is_array() => parse_content_blocks(value),
        Some(_) => {
            return Err(McpError::protocol(
                codes::INVALID_REQUEST,
                "Invalid MCP tools/call result",
            ));
        }
    };
    let mut extra = object.clone();
    for key in ["content", "structuredContent", "isError", "_meta"] {
        extra.remove(key);
    }
    Ok(CallToolResult {
        content,
        structured_content: object.get("structuredContent").cloned(),
        is_error: object.get("isError").and_then(Value::as_bool),
        extra,
    })
}

/// Runs a cleanup when dropped, for the subscription handles the client hands out.
pub struct CallbackGuard(Option<Box<dyn FnOnce() + Send + Sync>>);

impl CallbackGuard {
    fn new(cleanup: Box<dyn FnOnce() + Send + Sync>) -> Self {
        Self(Some(cleanup))
    }

    /// Unsubscribe now rather than at the end of scope.
    pub fn dispose(mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup();
        }
    }
}

impl Drop for CallbackGuard {
    fn drop(&mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_null_or_empty_cursor_ends_pagination() {
        let page = validate_list_page(
            "tools/list",
            "tools",
            &serde_json::json!({"tools": [], "nextCursor": Value::Null}),
            is_tool,
        )
        .expect("valid");
        assert_eq!(page.next_cursor, None);
        let page = validate_list_page(
            "tools/list",
            "tools",
            &serde_json::json!({"tools": [], "nextCursor": ""}),
            is_tool,
        )
        .expect("valid");
        assert_eq!(page.next_cursor, None);
    }

    #[test]
    fn a_missing_content_array_becomes_an_empty_list() {
        let result =
            validate_call_tool_result(&serde_json::json!({"structuredContent": {"ok": true}}))
                .expect("valid");
        assert!(result.content.is_empty());
        assert_eq!(
            result.structured_content,
            Some(serde_json::json!({"ok": true}))
        );
        let error = validate_call_tool_result(&serde_json::json!({"content": "not a list"}))
            .expect_err("invalid");
        assert_eq!(error.to_string(), "Invalid MCP tools/call result");
    }

    #[test]
    fn read_results_need_a_uri_and_text_or_blob() {
        let error =
            validate_read_resource_result(&serde_json::json!({"contents": [{"uri": "file:///a"}]}))
                .expect_err("invalid");
        assert_eq!(
            error.to_string(),
            "Invalid contents in MCP resources/read result"
        );
        let result = validate_read_resource_result(
            &serde_json::json!({"contents": [{"uri": "file:///a", "text": "hello"}]}),
        )
        .expect("valid");
        assert_eq!(result.contents.len(), 1);
        // Key order is a wire property, not a value one: this compares the value itself.
        assert_eq!(
            result.contents[0].to_value(),
            serde_json::json!({"uri": "file:///a", "text": "hello"})
        );
    }
}
