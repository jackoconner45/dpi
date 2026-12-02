// The part of the MCP integration that talks to servers, from `extensions/mcp/runtime.ts`:
// connections, transports and OAuth.
//
// One connection per configured server, reconnected lazily when a call finds it gone. A failed
// server never fails the session: it records its state and error, which `/mcp` and `dpi mcp list`
// show.
//
// ## Differences the port documents
//
//   * **The client version is a parameter.** The original sends its module-level `VERSION` constant;
//     this crate has [`crate::config::PackageInfo`] instead of a constant, so the host passes the
//     version it sends.
//   * **Cancellation is a shared `AbortController`.** The original's `shutdown` signal cancels a
//     connect in progress; [`dpi_mcp::AbortController`] is the same thing.
//   * **Timers.** The original sleeps with `timers/promises` and aborts through the shutdown signal;
//     here the waits are `tokio::time::sleep` raced against the shutdown flag.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use dpi_ai_core::{JsNumber, JsonValue};
use dpi_mcp::client::{CallbackGuard, NotificationListener};
use dpi_mcp::protocol::types::{
    CallToolResult, ListResourceTemplatesResult, ListResourcesResult, ReadResourceResult, Resource,
    ResourceTemplate, Root, ServerCapabilities, Tool as McpTool,
};
use dpi_mcp::transports::stdio::{StdioTransport, StdioTransportOptions};
use dpi_mcp::transports::streamable_http::{
    StreamableHttpTransport, StreamableHttpTransportOptions,
};
use dpi_mcp::transports::transport::McpTransport;
use dpi_mcp::{
    AuthProvider, ClientState, McpClient, McpClientOptions, McpError, McpRequestOptions, codes,
};

use crate::extensions::mcp::config::McpServerEntry;
use crate::extensions::mcp::log::McpServerLog;
use crate::extensions::mcp::oauth::{
    McpAuthProvider, McpOAuthCredentialStore, McpOAuthSettings, create_mcp_auth_provider,
    oauth_settings_from_config,
};
use crate::extensions::mcp::resources::McpResourceServer;
use crate::extensions::mcp::tools::McpToolCaller;
use crate::resolve_config_value::resolve_config_value_or_throw;

/// The request timeout of a server that does not configure one.
pub const DEFAULT_TIMEOUT_SECONDS: f64 = 60.0;

/// Delays between attempts to connect to an HTTP server that failed with a transient error.
const CONNECT_RETRY_DELAYS_MS: [u64; 2] = [250, 1_000];

/// The state a server's connection is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerState {
    /// The transport is being opened and the handshake run.
    Connecting,
    /// The handshake succeeded and the tools were listed.
    Connected,
    /// The connection dropped; the next call reconnects.
    Disconnected,
    /// The server rejected the stored credentials, so the user signs in.
    NeedsAuth,
    /// Connecting failed and the error is recorded.
    Failed,
    /// Shut down.
    Closed,
}

impl ServerState {
    /// The state's name, as `/mcp` and `dpi mcp list` print it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ServerState::Connecting => "connecting",
            ServerState::Connected => "connected",
            ServerState::Disconnected => "disconnected",
            ServerState::NeedsAuth => "needs-auth",
            ServerState::Failed => "failed",
            ServerState::Closed => "closed",
        }
    }
}

/// Builds a server's transport. `cwd` is the session's working directory, which a stdio server's
/// relative `cwd` resolves against.
pub type McpTransportFactory = Arc<
    dyn Fn(
            &McpServerEntry,
            &Path,
            Option<Arc<dyn AuthProvider>>,
        ) -> Result<Arc<dyn McpTransport>, String>
        + Send
        + Sync,
>;

/// `providerToken`: the current token of a dpi provider, for servers with `auth.provider`.
pub type ProviderTokenReader = Arc<
    dyn Fn(&str) -> Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>> + Send + Sync,
>;

/// A server's tools changed, which registers or hides them.
pub type ConnectionListener = Arc<dyn Fn(&McpServerConnection) + Send + Sync>;

/// What a connection reports to its owner.
pub struct McpServerConnectionCallbacks {
    /// The server's tool list changed.
    pub on_tools: ConnectionListener,
    /// `state`, `error` or `tools` changed.
    pub on_change: Option<ConnectionListener>,
    /// Receives the server's `notifications/message`.
    pub log: Option<Arc<McpServerLog>>,
}

/// How to build one server's connection.
pub struct McpServerConnectionOptions {
    /// The configured server.
    pub entry: McpServerEntry,
    /// The session's working directory, for stdio servers.
    pub cwd: PathBuf,
    /// The client version the handshake reports.
    pub client_version: String,
    /// Builds the transport.
    pub create_transport: McpTransportFactory,
    /// The OAuth credential store.
    pub credentials: Arc<McpOAuthCredentialStore>,
    /// The current token of a dpi provider, for servers with `auth.provider`.
    pub provider_token: Option<ProviderTokenReader>,
    /// What the connection reports.
    pub callbacks: McpServerConnectionCallbacks,
}

/// One configured server.
pub struct McpServerConnection {
    entry: McpServerEntry,
    cwd: PathBuf,
    client_version: String,
    create_transport: McpTransportFactory,
    auth_provider: Option<Arc<dyn McpAuthProvider>>,
    callbacks: McpServerConnectionCallbacks,
    state: Mutex<ConnectionState>,
    /// Serialises opens, so two calls never start two transports.
    open_lock: tokio::sync::Mutex<()>,
    /// The connection itself, for the client listeners it installs: a listener that captured an
    /// `Arc` would keep the connection alive forever.
    self_ref: std::sync::OnceLock<std::sync::Weak<Self>>,
    shutdown: dpi_mcp::AbortController,
}

/// The mutable half of a connection.
#[derive(Default)]
struct ConnectionState {
    state: Option<ServerState>,
    error: Option<String>,
    tools: Vec<McpTool>,
    /// Whether the server offers resources, which the resource tools list and read on demand. They
    /// are not listed at connect: listing every resource can take long (a large drive, say).
    has_resources: bool,
    /// Server instructions from `initialize`, describing its tools as a group.
    instructions: Option<String>,
    /// The last OAuth challenge from the server, shared with the auth provider that records it.
    challenge: Arc<Mutex<Option<dpi_mcp::oauth::types::OAuthChallenge>>>,
    client: Option<Arc<McpClient>>,
}

impl McpServerConnection {
    /// A connection that has not started connecting.
    #[must_use]
    pub fn new(options: McpServerConnectionOptions) -> Arc<Self> {
        let McpServerConnectionOptions {
            entry,
            cwd,
            client_version,
            create_transport,
            credentials,
            provider_token,
            callbacks,
        } = options;
        let url = oauth_url(&entry);
        let provider = entry.config.auth_provider().map(str::to_owned);
        let challenges: Arc<Mutex<Option<dpi_mcp::oauth::types::OAuthChallenge>>> =
            Arc::new(Mutex::new(None));
        let challenge = Arc::clone(&challenges);
        let auth_provider: Option<Arc<dyn McpAuthProvider>> = match url {
            Some(url) => Some(create_mcp_auth_provider(
                crate::extensions::mcp::oauth::McpAuthProviderOptions {
                    server_url: url.clone(),
                    store: credentials.for_server(&entry.name, &url),
                    settings: settings_loader(entry.name.clone(), entry.config.clone()),
                    on_challenge: Arc::new(move |recorded| {
                        *challenges
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(recorded);
                    }),
                    // A refresh never redirects, so the loopback URI the settings name is the only
                    // redirect the client needs, and a build without Client ID Metadata Documents
                    // publishes none - both are the original's defaults for `pi`.
                    client_name: crate::config::DEFAULT_APP_NAME.to_owned(),
                    client_metadata_documents: None,
                    redirect_url: None,
                    fetch: Arc::new(dpi_mcp::fetch_reqwest::ReqwestFetch::new()),
                },
            )),
            // Read on every request with the provider's own refreshes; MCP stores no copy.
            None => provider.map(|provider| {
                Arc::new(ProviderTokenAuth {
                    provider,
                    reader: provider_token.clone(),
                }) as Arc<dyn McpAuthProvider>
            }),
        };
        let connection = Arc::new(Self {
            entry,
            cwd,
            client_version,
            create_transport,
            auth_provider,
            callbacks,
            state: Mutex::new(ConnectionState {
                state: Some(ServerState::Connecting),
                challenge: Arc::clone(&challenge),
                ..ConnectionState::default()
            }),
            open_lock: tokio::sync::Mutex::new(()),
            self_ref: std::sync::OnceLock::new(),
            shutdown: dpi_mcp::AbortController::new(),
        });
        let _ = connection.self_ref.set(Arc::downgrade(&connection));
        connection
    }

    /// The connection itself, for a listener or a method that needs an `Arc`.
    fn this(&self) -> Arc<Self> {
        self.self_ref
            .get()
            .and_then(std::sync::Weak::upgrade)
            .expect("a connection is created through new()")
    }

    /// The server's configured name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.entry.name
    }

    /// The configured entry.
    #[must_use]
    pub fn entry(&self) -> &McpServerEntry {
        &self.entry
    }

    /// The connection's state.
    #[must_use]
    pub fn state(&self) -> ServerState {
        self.lock().state.unwrap_or(ServerState::Connecting)
    }

    /// Why the connection failed or dropped, when it did.
    #[must_use]
    pub fn error(&self) -> Option<String> {
        self.lock().error.clone()
    }

    /// The server's tools as of the last `tools/list`.
    #[must_use]
    pub fn tools(&self) -> Vec<McpTool> {
        self.lock().tools.clone()
    }

    /// Whether the server offers resources.
    #[must_use]
    pub fn has_resources(&self) -> bool {
        self.lock().has_resources
    }

    /// The server's `initialize` instructions, trimmed.
    #[must_use]
    pub fn instructions(&self) -> Option<String> {
        self.lock().instructions.clone()
    }

    /// The last challenge the server sent, whose scope a sign-in asks for.
    #[must_use]
    pub fn challenge(&self) -> Option<dpi_mcp::oauth::types::OAuthChallenge> {
        self.lock()
            .challenge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Clears the recorded challenge, after a sign-in answered it.
    pub fn clear_challenge(&self) {
        *self
            .lock()
            .challenge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// The server's request timeout: its configured seconds, or the default.
    #[must_use]
    pub fn timeout_ms(&self) -> f64 {
        self.entry
            .config
            .as_object()
            .get("timeout")
            .and_then(JsonValue::as_number)
            .map_or(DEFAULT_TIMEOUT_SECONDS, JsNumber::get)
            * 1000.0
    }

    /// The server's URL when it authenticates with OAuth.
    #[must_use]
    pub fn oauth_url(&self) -> Option<String> {
        oauth_url(&self.entry)
    }

    /// The entry's OAuth settings.
    ///
    /// # Errors
    ///
    /// Returns the reason a configured secret could not be resolved.
    pub fn oauth_settings(&self) -> Result<McpOAuthSettings, String> {
        oauth_settings_from_config(&self.entry.name, &self.entry.config)
    }

    fn is_closed(&self) -> bool {
        self.shutdown.signal().is_aborted()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ConnectionState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn changed(&self) {
        if let Some(on_change) = &self.callbacks.on_change {
            on_change(self);
        }
    }

    /// The connected client, connecting first when there is none.
    ///
    /// # Errors
    ///
    /// Returns the reason the connection could not be opened, which the caller shows as a failure.
    pub async fn get_client(&self) -> Result<Arc<McpClient>, McpError> {
        if self.is_closed() {
            return Err(McpError::Transport(format!(
                "MCP server \"{}\" is shut down",
                self.entry.name
            )));
        }
        if let Some(client) = self.connected_client() {
            return Ok(client);
        }
        let _guard = self.open_lock.lock().await;
        if let Some(client) = self.connected_client() {
            return Ok(client);
        }
        self.open().await
    }

    fn connected_client(&self) -> Option<Arc<McpClient>> {
        self.lock()
            .client
            .as_ref()
            .filter(|client| client.connection_state() == ClientState::Connected)
            .map(Arc::clone)
    }

    /// Runs `run` with the client, reconnecting when needed. `read_only` requests are retried once
    /// after a transient HTTP error; tool calls are not, since they may have run.
    async fn with_client<T>(
        &self,
        run: impl Fn(
            Arc<McpClient>,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<T, McpError>> + Send>>
        + Send
        + Sync,
        read_only: bool,
    ) -> Result<T, McpError> {
        let mut attempt = 1;
        loop {
            let client = self.get_client().await?;
            match run(Arc::clone(&client)).await {
                Ok(value) => return Ok(value),
                Err(error) => {
                    if read_only && attempt == 1 && is_transient_http(&error) {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(CONNECT_RETRY_DELAYS_MS[0])).await;
                        continue;
                    }
                    if matches!(error, McpError::SessionExpired { .. }) && attempt == 1 {
                        // The server no longer knows the session (restart, deploy), so it did not run
                        // the request. Retry once on a new session. The old client is detached but
                        // not closed: closing would fail its other in-flight calls, which instead get
                        // the same 404 and retry the same way.
                        attempt += 1;
                        {
                            let mut state = self.lock();
                            if state
                                .client
                                .as_ref()
                                .is_some_and(|current| Arc::ptr_eq(current, &client))
                            {
                                state.client = None;
                            }
                        }
                        continue;
                    }
                    if !self.needs_sign_in(&error) {
                        return Err(error);
                    }
                    self.drop_client(Arc::clone(&client)).await;
                    self.mark_needs_auth();
                    return Err(McpError::Transport(sign_in_required_message(&self.entry)));
                }
            }
        }
    }

    /// OAuth servers that still reject the request after a refresh need the user to sign in again.
    fn needs_sign_in(&self, error: &McpError) -> bool {
        matches!(
            error,
            McpError::OAuth(dpi_mcp::OAuthError::AuthorizationRequired)
        ) || (self.auth_provider.is_some() && matches!(error, McpError::AuthRequired { .. }))
    }

    fn mark_needs_auth(&self) {
        let mut state = self.lock();
        state.state = Some(ServerState::NeedsAuth);
        state.error = None;
        drop(state);
        self.changed();
    }

    async fn drop_client(&self, client: Arc<McpClient>) {
        {
            let mut state = self.lock();
            if state
                .client
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &client))
            {
                state.client = None;
            }
        }
        let _ = client.close().await;
    }

    /// Connects again with fresh credentials, for example after signing in.
    ///
    /// # Errors
    ///
    /// Returns the reason the new connection could not be opened.
    pub async fn reconnect(&self) -> Result<(), McpError> {
        let client = self.lock().client.clone();
        if let Some(client) = client {
            self.drop_client(client).await;
        }
        self.get_client().await.map(|_| ())
    }

    /// Disconnects after the stored credentials were removed.
    pub async fn sign_out(&self) {
        let client = self.lock().client.clone();
        if let Some(client) = client {
            self.drop_client(client).await;
        }
        if !self.is_closed() {
            self.mark_needs_auth();
        }
    }

    /// Opens the connection, retrying transient HTTP failures.
    async fn open(&self) -> Result<Arc<McpClient>, McpError> {
        {
            let mut state = self.lock();
            state.state = Some(ServerState::Connecting);
        }
        self.changed();
        let retries: &[u64] = if self.entry.config.url().is_some() {
            &CONNECT_RETRY_DELAYS_MS
        } else {
            &[]
        };
        let mut attempt = 0;
        loop {
            match self.connect_once().await {
                Ok(client) => return Ok(client),
                Err(error) => {
                    let delay = retries.get(attempt).copied();
                    attempt += 1;
                    match delay {
                        Some(delay) if !self.is_closed() && is_transient_http(&error) => {
                            tokio::time::sleep(Duration::from_millis(delay)).await;
                            if self.is_closed() {
                                return Err(self.connect_failed(error));
                            }
                        }
                        _ => return Err(self.connect_failed(error)),
                    }
                }
            }
        }
    }

    /// One connect attempt: the transport, the handshake, the tool list.
    async fn connect_once(&self) -> Result<Arc<McpClient>, McpError> {
        let cwd = self.cwd.clone();
        let roots: Vec<Root> = vec![Root {
            uri: url::Url::from_directory_path(&cwd)
                .map(|url| url.to_string())
                .unwrap_or_default(),
            name: cwd
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
        }];
        let mut options = McpClientOptions::new("dpi", self.client_version.clone());
        options.request_timeout_ms = Some(self.timeout_ms());
        let roots = Arc::new(roots);
        options.roots = Some(Arc::new(move || Ok(roots.as_ref().clone())));
        let client = Arc::new(McpClient::new(options));
        let log = self.callbacks.log.clone();
        let server = self.entry.name.clone();
        let message_listener: Option<CallbackGuard> = log.map(|log| {
            client.on_notification(
                "notifications/message",
                Arc::new(move |params: Option<&dpi_mcp::js_json::Json>| {
                    let value =
                        params.map_or(JsonValue::Null, |params| JsonValue::from(params.to_value()));
                    log.write(&server, &value, epoch_ms());
                }) as NotificationListener,
            )
        });
        let transport = (self.create_transport)(
            &self.entry,
            &self.cwd,
            self.auth_provider
                .clone()
                .map(|provider| Arc::new(McpAuthAdapter(provider)) as Arc<dyn AuthProvider>),
        )
        .map_err(McpError::Transport)?;
        let tools_listener_client = Arc::clone(&client);
        let result = async {
            client.connect(Arc::clone(&transport)).await?;
            let changes_connection = self.this();
            client.on_notification(
                "notifications/tools/list_changed",
                Arc::new(move |_: Option<&dpi_mcp::js_json::Json>| {
                    let connection = Arc::clone(&changes_connection);
                    let client = Arc::clone(&tools_listener_client);
                    tokio::spawn(async move { connection.refresh_tools(client).await });
                }) as NotificationListener,
            );
            let close_connection = self.this();
            let client_for_close = Arc::clone(&client);
            client.on_close(Arc::new(move || {
                close_connection.handle_client_close(Arc::clone(&client_for_close));
            }));
            // Servers without the tools capability (prompts or resources only) do not answer
            // `tools/list`.
            let capabilities = client.server_capabilities();
            let tools = if capabilities
                .as_ref()
                .is_some_and(|capabilities: &ServerCapabilities| capabilities.contains_key("tools"))
            {
                client.list_tools(&McpRequestOptions::default()).await?
            } else {
                Vec::new()
            };
            if self.is_closed() {
                return Err(McpError::Transport("shut down while connecting".to_owned()));
            }
            if client.connection_state() != ClientState::Connected {
                return Err(McpError::Transport(
                    "connection closed during setup".to_owned(),
                ));
            }
            Ok(tools)
        }
        .await;
        if let Some(listener) = message_listener {
            listener.dispose();
        }
        match result {
            Ok(tools) => {
                let capabilities = client.server_capabilities();
                let instructions = client.instructions();
                {
                    let mut state = self.lock();
                    state.client = Some(Arc::clone(&client));
                    state.tools = tools;
                    state.has_resources = capabilities
                        .as_ref()
                        .is_some_and(|capabilities| capabilities.contains_key("resources"));
                    state.instructions = instructions.filter(|text| !text.trim().is_empty());
                    state.state = Some(ServerState::Connected);
                    state.error = None;
                }
                (self.callbacks.on_tools)(self);
                self.changed();
                Ok(client)
            }
            Err(error) => {
                drop(client);
                Err(error)
            }
        }
    }

    /// Records a failed connect and returns the error the caller reports.
    fn connect_failed(&self, error: McpError) -> McpError {
        if self.needs_sign_in(&error) && !self.is_closed() {
            self.mark_needs_auth();
            return McpError::Transport(sign_in_required_message(&self.entry));
        }
        // A stdio server's stderr is not part of this text: the transport factory answers an
        // `Arc<dyn McpTransport>`, which erases `StdioTransport::stderr`, so the error is the
        // client's message alone. The original appends the tail of the failed server's stderr.
        let message = error.message();
        {
            let mut state = self.lock();
            state.state = Some(if self.is_closed() {
                ServerState::Closed
            } else {
                ServerState::Failed
            });
            state.error = Some(message.clone());
        }
        self.changed();
        McpError::Transport(format!(
            "MCP server \"{}\" failed to connect: {message}",
            self.entry.name
        ))
    }

    /// The transport dropped. The next call reconnects; until then the status shows why.
    fn handle_client_close(&self, client: Arc<McpClient>) {
        {
            let mut state = self.lock();
            let is_current = state
                .client
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &client));
            if !is_current || self.is_closed() {
                return;
            }
            state.client = None;
            state.state = Some(ServerState::Disconnected);
            state.error = Some("Connection closed".to_owned());
        }
        self.changed();
    }

    /// Lists the tools again after the server said they changed.
    async fn refresh_tools(&self, client: Arc<McpClient>) {
        let outcome = client.list_tools(&McpRequestOptions::default()).await;
        let mut notify_tools = false;
        {
            let mut state = self.lock();
            let is_current = state
                .client
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &client));
            if !is_current || self.is_closed() {
                return;
            }
            match outcome {
                Ok(tools) => {
                    state.tools = tools;
                    notify_tools = true;
                }
                Err(error) => {
                    state.error = Some(format!("Failed to refresh tools: {}", error.message()));
                }
            }
        }
        if notify_tools {
            (self.callbacks.on_tools)(self);
        }
        self.changed();
    }

    /// Resolves once no transport of this server is open, including one that was still connecting.
    pub async fn close(&self) {
        self.shutdown.abort("closed");
        {
            let mut state = self.lock();
            state.state = Some(ServerState::Closed);
        }
        self.changed();
        let client = self.lock().client.take();
        if let Some(client) = client {
            let _ = client.close().await;
        }
        if let Some(provider) = &self.auth_provider {
            provider.settled().await;
        }
    }
}

/// Why a transient failure is worth another attempt: network failures and overloaded or restarting
/// servers.
fn is_transient_http(error: &McpError) -> bool {
    match error {
        McpError::Http { status, .. } => {
            *status == 408 || *status == 429 || (*status >= 500 && *status != 501)
        }
        // `TypeError` in the original is a failed fetch.
        McpError::Transport(_) | McpError::Io(_) => true,
        _ => false,
    }
}

/// The message a user sees when an OAuth server needs a sign-in.
#[must_use]
pub fn sign_in_required_message(entry: &McpServerEntry) -> String {
    let provider = entry.config.auth_provider();
    format!(
        "MCP server \"{}\" requires sign-in. Run {} to sign in.",
        entry.name,
        match provider {
            Some(provider) => format!("/login {provider}"),
            None => "/mcp".to_owned(),
        }
    )
}

/// HTTP servers authenticate with OAuth unless the config supplies an `Authorization` header or
/// `auth`.
#[must_use]
pub fn uses_oauth(entry: &McpServerEntry) -> bool {
    if entry.config.url().is_none() {
        return false;
    }
    if entry.config.auth_provider().is_some() {
        return false;
    }
    !entry
        .config
        .as_object()
        .get("headers")
        .and_then(JsonValue::as_object)
        .is_some_and(|headers| {
            headers
                .keys()
                .any(|header| header.eq_ignore_ascii_case("authorization"))
        })
}

/// The server URL when the server authenticates with OAuth.
fn oauth_url(entry: &McpServerEntry) -> Option<String> {
    if !uses_oauth(entry) {
        return None;
    }
    entry.config.url().map(str::to_owned)
}

/// The settings loader a connection's auth provider calls when it refreshes.
fn settings_loader(
    server: String,
    config: crate::mcp_servers::McpServerConfig,
) -> Arc<dyn Fn() -> Result<McpOAuthSettings, String> + Send + Sync> {
    Arc::new(move || oauth_settings_from_config(&server, &config))
}

/// `~` and `~/…` name the home directory, like in a shell.
#[must_use]
pub fn expand_home(value: &str) -> String {
    let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) else {
        return value.to_owned();
    };
    let home = home.to_string_lossy().into_owned();
    if value == "~" {
        return home;
    }
    match value.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None => value.to_owned(),
    }
}

/// The transport a server config describes, `createDefaultTransport`.
///
/// # Errors
///
/// Returns the reason a configured header, environment value or URL was refused.
pub fn create_default_transport(
    entry: &McpServerEntry,
    cwd: &Path,
    auth_provider: Option<Arc<dyn AuthProvider>>,
) -> Result<Arc<dyn McpTransport>, String> {
    let config = &entry.config;
    if let Some(url) = config.url() {
        let mut options = StreamableHttpTransportOptions::new(
            url::Url::parse(url).map_err(|error| error.to_string())?,
            // The original uses the runtime's global `fetch`; the crate's reqwest-backed fetcher is
            // its counterpart.
            Arc::new(dpi_mcp::fetch_reqwest::ReqwestFetch::new()),
        );
        options.headers = http_headers(config, &entry.name)?;
        options.auth_provider = auth_provider;
        return Ok(Arc::new(StreamableHttpTransport::new(options)));
    }
    let mut options = StdioTransportOptions::new(expand_home(
        config
            .as_object()
            .get("command")
            .and_then(JsonValue::as_str)
            .unwrap_or_default(),
    ));
    if let Some(args) = config.as_object().get("args").and_then(JsonValue::as_array) {
        options = options.args(
            args.iter()
                .filter_map(JsonValue::as_str)
                .map(expand_home)
                .collect::<Vec<_>>(),
        );
    }
    if let Some(env) = config.as_object().get("env").and_then(JsonValue::as_object) {
        for (key, value) in env.iter() {
            let label = format!("MCP server \"{}\" env \"{key}\"", entry.name);
            let resolved =
                resolve_config_value_or_throw(value.as_str().unwrap_or_default(), &label, None)
                    .map_err(|error| error.message())?;
            options = options.env(key, resolved);
        }
    }
    let cwd_value = config
        .as_object()
        .get("cwd")
        .and_then(JsonValue::as_str)
        .unwrap_or(".");
    options.cwd = Some(if Path::new(cwd_value).is_absolute() {
        PathBuf::from(expand_home(cwd_value))
    } else {
        cwd.join(expand_home(cwd_value))
    });
    // Kept on the transport's attach point so a failed connect can report the last stderr lines.
    options.stderr_piped = true;
    Ok(Arc::new(StdioTransport::new(options)))
}

/// The headers of an HTTP server, with their config values resolved.
fn http_headers(
    config: &crate::mcp_servers::McpServerConfig,
    server: &str,
) -> Result<dpi_mcp::HeaderMap, String> {
    let mut headers = dpi_mcp::HeaderMap::new();
    let Some(configured) = config
        .as_object()
        .get("headers")
        .and_then(JsonValue::as_object)
    else {
        return Ok(headers);
    };
    for (key, value) in configured.iter() {
        let label = format!("MCP server \"{server}\" header \"{key}\"");
        let resolved =
            resolve_config_value_or_throw(value.as_str().unwrap_or_default(), &label, None)
                .map_err(|error| error.message())?;
        headers.set(key, &resolved);
    }
    Ok(headers)
}

/// Milliseconds since the epoch, `Date.now()`.
fn epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

/// A connection's auth provider as the transport's provider.
struct McpAuthAdapter(Arc<dyn McpAuthProvider>);

#[async_trait]
impl AuthProvider for McpAuthAdapter {
    async fn token(&self) -> Result<Option<String>, McpError> {
        self.0.token().await
    }

    async fn on_unauthorized(&self, context: dpi_mcp::UnauthorizedContext) -> Result<(), McpError> {
        self.0.on_unauthorized(context).await
    }
}

/// A dpi provider's token as an auth provider, read on every request so the provider's own refreshes
/// apply.
struct ProviderTokenAuth {
    provider: String,
    reader: Option<ProviderTokenReader>,
}

#[async_trait]
impl AuthProvider for ProviderTokenAuth {
    async fn token(&self) -> Result<Option<String>, McpError> {
        match &self.reader {
            Some(reader) => Ok((reader)(&self.provider).await),
            None => Ok(None),
        }
    }

    async fn on_unauthorized(
        &self,
        _context: dpi_mcp::UnauthorizedContext,
    ) -> Result<(), McpError> {
        Err(McpError::AuthRequired {
            body: String::new(),
            www_authenticate: None,
        })
    }
}

#[async_trait]
impl McpAuthProvider for ProviderTokenAuth {
    async fn settled(&self) {}
}

#[async_trait]
impl McpToolCaller for McpServerConnection {
    async fn call_tool(
        &self,
        name: &str,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        options: &McpRequestOptions,
    ) -> Result<CallToolResult, McpError> {
        let name_owned = name.to_owned();
        let options = options.clone();
        self.with_client(
            move |client| {
                let name = name_owned.clone();
                let arguments = arguments.clone();
                let options = options.clone();
                Box::pin(async move { client.call_tool(&name, arguments, &options).await })
            },
            false,
        )
        .await
    }
}

#[async_trait]
impl McpResourceServer for McpServerConnection {
    fn name(&self) -> &str {
        &self.entry.name
    }

    fn timeout_ms(&self) -> f64 {
        McpServerConnection::timeout_ms(self)
    }

    async fn resources_page(
        &self,
        cursor: Option<&str>,
        options: &McpRequestOptions,
    ) -> Result<ListResourcesResult, McpError> {
        let cursor = cursor.map(str::to_owned);
        let options = options.clone();
        self.with_client(
            move |client| {
                let cursor = cursor.clone();
                let options = options.clone();
                Box::pin(async move {
                    client
                        .list_resources_page(cursor.as_deref(), &options)
                        .await
                })
            },
            true,
        )
        .await
    }

    async fn resource_templates_page(
        &self,
        cursor: Option<&str>,
        options: &McpRequestOptions,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        let cursor = cursor.map(str::to_owned);
        let options = options.clone();
        self.with_client(
            move |client| {
                let cursor = cursor.clone();
                let options = options.clone();
                Box::pin(async move {
                    match client
                        .list_resource_templates_page(cursor.as_deref(), &options)
                        .await
                    {
                        // Servers that do not implement `resources/templates/list` have no templates.
                        Err(McpError::Protocol { code, .. }) if code == codes::METHOD_NOT_FOUND => {
                            Ok(ListResourceTemplatesResult {
                                resource_templates: Vec::new(),
                                next_cursor: None,
                            })
                        }
                        Err(error) => Err(error),
                        Ok(page) => Ok(page),
                    }
                })
            },
            true,
        )
        .await
    }

    async fn all_resources(&self, options: &McpRequestOptions) -> Result<Vec<Resource>, McpError> {
        let options = options.clone();
        self.with_client(
            move |client| {
                let options = options.clone();
                Box::pin(async move { client.list_resources(&options).await })
            },
            true,
        )
        .await
    }

    async fn all_resource_templates(
        &self,
        options: &McpRequestOptions,
    ) -> Result<Vec<ResourceTemplate>, McpError> {
        let options = options.clone();
        self.with_client(
            move |client| {
                let options = options.clone();
                Box::pin(async move {
                    match client.list_resource_templates(&options).await {
                        Err(McpError::Protocol { code, .. }) if code == codes::METHOD_NOT_FOUND => {
                            Ok(Vec::new())
                        }
                        Err(error) => Err(error),
                        Ok(templates) => Ok(templates),
                    }
                })
            },
            true,
        )
        .await
    }

    async fn read_resource(
        &self,
        uri: &str,
        options: &McpRequestOptions,
    ) -> Result<ReadResourceResult, McpError> {
        let uri = uri.to_owned();
        let options = options.clone();
        self.with_client(
            move |client| {
                let uri = uri.clone();
                let options = options.clone();
                Box::pin(async move { client.read_resource(&uri, &options).await })
            },
            true,
        )
        .await
    }
}
