// The built-in MCP integration, ported from `extensions/mcp/index.ts`.
//
// Connects the servers from `mcp.json` and the servers extensions register with
// `dpi.registerMcpServer()` when a session starts, and servers registered later right away. A server
// in `mcp.json` takes precedence over a registered server of the same name. Connections run in the
// background: the first prompt waits only for servers with `direct` tools, and codemode scripts,
// `tool_search`, and the resource tools wait for the servers they need when they run. Tools are
// registered as `mcp__<server>__<tool>`.
//
// ## The seam
//
// The original's factory receives `dpi: ExtensionAPI` and calls `dpi.registerTool`, `dpi.getAllTools`,
// `dpi.getActiveTools`, `dpi.setActiveTools`, `dpi.getMcpServers`, `ctx.ui.notify`, `dpi.on(...)` and
// `dpi.registerCommand`. This port keeps the state machine and turns that surface into
// [`McpSession`], which a host implements over the running session. The events the original
// subscribes to are methods here, and [`McpExtensionHost::on_extension_event`] routes an
// [`ExtensionEvent`](crate::extensions::ExtensionEvent) to them, so a host that dispatches events
// needs one call rather than a match.
//
// What the port does not carry, and why:
//
//   * **`registerToolRenderer`.** Session rows are the interactive mode's; a resumed transcript that
//     names an `mcp__…` tool does not yet draw a custom row.
//   * **The per-input `reachesTools` answer.** `ToolInfo` carries only whether a tool reaches other
//     tools, not the closure that reads its arguments, so a call to such a tool waits for *every*
//     server instead of the ones the call names. Waiting longer is safe: a server that offers no
//     match still answers its own tool list before the call starts.
//
// ## The `mcp_servers` section
//
// Servers whose tools are not declared to the model are invisible to it: codemode scripts and
// `tool_search` find them, but neither lists the servers. The section names each one, how its tools
// are reached, and a one-line summary, and it shrinks to fit: descriptions shrink first, then the
// last servers are left out and counted. [`McpExtensionHost::servers_section`] renders it from the
// live state, and the host splices it into the system prompt's sections.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use dpi_agent::AgentTool;
use dpi_ai_core::JsonValue;
use dpi_mcp::{create_mcp_tool_name, mcp_namespace, mcp_server_summary};

use crate::core::agent_session::tools::{
    ToolDefinition as SessionToolDefinition, ToolExposure as SessionToolExposure, ToolInfo,
    ToolSource,
};
use crate::extensions::codemode::tool::CODEMODE_TOOL_NAME;
use crate::extensions::mcp::cli::{
    McpSignInError, McpSignInOptions, RedirectUrlPrompt, sign_in_mcp_server,
};
use crate::extensions::mcp::config::{
    LoadedMcpConfig, McpConfigLoadOptions, McpConfigScope, McpExposure, McpServerConfig,
    McpServerConfigPatch, McpServerEntry, get_mcp_tool_exposure, load_mcp_config,
    update_mcp_server_config,
};
use crate::extensions::mcp::log::McpServerLog;
use crate::extensions::mcp::oauth::McpOAuthCredentialStore;
use crate::extensions::mcp::resources::{
    McpResourceServer, McpResourceToolOptions, create_mcp_resource_tool_definitions,
};
use crate::extensions::mcp::runtime::{
    McpServerConnection, McpServerConnectionCallbacks, McpServerConnectionOptions,
    McpTransportFactory, ProviderTokenReader, ServerState, create_default_transport,
};
use crate::extensions::mcp::tools::{
    McpToolCaller, McpToolDefinitionOptions, create_mcp_tool_definition,
};
use crate::extensions::tool_definition::{ToolExposure, ToolNamespace};
use crate::extensions::tool_search::tool::TOOL_SEARCH_TOOL_NAME;
use crate::extensions::{Extension, ExtensionError, ExtensionEvent, ExtensionHost, ExtensionReply};
use crate::mcp_servers::{
    LIST_MCP_RESOURCE_TEMPLATES_TOOL, LIST_MCP_RESOURCES_TOOL, READ_MCP_RESOURCE_TOOL,
    RegisteredMcpServer,
};
use crate::truncate::slice_head;

/// Name of the system prompt section that lists the servers whose tools are not declared.
pub const MCP_SERVERS_SECTION: &str = "mcp_servers";

/// Characters of a server description in the section, as Codex allows for deferred namespaces.
const MAX_SERVER_DESCRIPTION_CHARS: usize = 250;

/// Characters of the whole section. Descriptions shrink to fit; when the server lines alone do not
/// fit, the last servers are left out and counted in a closing line.
pub const MAX_SERVERS_SECTION_CHARS: usize = 4096;

/// How long the first prompt waits for servers with `direct` tools that are still connecting.
pub const DEFAULT_STARTUP_WAIT_MS: u64 = 10_000;

/// The resource tools, which reach every server rather than one.
const RESOURCE_TOOL_NAMES: [&str; 3] = [
    LIST_MCP_RESOURCES_TOOL,
    LIST_MCP_RESOURCE_TEMPLATES_TOOL,
    READ_MCP_RESOURCE_TOOL,
];

/// The source a registered MCP tool reports, `builtin:mcp`.
const MCP_TOOL_SOURCE: &str = "builtin:mcp";

/// `Usage: /mcp, /mcp login [server], /mcp logout [server], /mcp reconnect [server]`.
pub const MCP_USAGE: &str =
    "Usage: /mcp, /mcp login [server], /mcp logout [server], /mcp reconnect [server]";

/// How a server's tools reach the model, as the manager describes it.
// Ported surface for the `/mcp` manager UI, which the interactive host wires next.
#[allow(dead_code)]
fn exposure_description(exposure: McpExposure) -> &'static str {
    match exposure {
        McpExposure::Codemode => "called from codemode scripts, which find them with searchTools()",
        McpExposure::Deferred => {
            "not declared until tool_search loads them, then called directly; no codemode needed"
        }
        McpExposure::Direct => "declared to the model like built-in tools",
        McpExposure::Hidden => "unreachable",
    }
}

/// The level of a notification, `ctx.ui.notify(message, level)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyLevel {
    /// Ordinary information.
    Info,
    /// Something the user should look at.
    Warning,
    /// Something that failed.
    Error,
}

/// What the MCP extension asks of the session, the members of `dpi` it calls.
pub trait McpSession: Send + Sync {
    /// `registerTool`: adds or replaces a tool of this name in the session's registry.
    fn register_tool(&self, tool: SessionToolDefinition);

    /// `getAllTools`: every registered tool, with the exposure and namespace it declared.
    fn all_tools(&self) -> Vec<ToolInfo>;

    /// `getActiveTools`: the names currently declared to the model.
    fn get_active_tools(&self) -> Vec<String>;

    /// `setActiveTools`: replaces the declared set.
    fn set_active_tools(&self, names: &[String]);

    /// `dpi.getMcpServers()`: the servers extensions registered, in registration order.
    fn get_mcp_servers(&self) -> Vec<RegisteredMcpServer>;

    /// `ctx.ui.notify`: tells the user something. A host without a UI may drop it.
    fn notify(&self, _message: &str, _level: NotifyLevel) {}
}

/// Where a session runs, `ctx`'s members the extension reads.
#[derive(Clone, Debug)]
pub struct McpStartContext {
    /// The session's working directory, which stdio servers resolve relative paths against.
    pub cwd: PathBuf,
    /// The agent directory holding `mcp.json`, `mcp-auth.json` and `mcp.log`.
    pub agent_dir: PathBuf,
    /// Whether the project is trusted, so its `.dpi/mcp.json` is read.
    pub project_trusted: bool,
}

/// What [`McpExtensionHost`] is told beyond the session, `McpExtensionOptions`.
#[derive(Default)]
pub struct McpExtensionOptions {
    /// Reads the configuration. Defaults to `mcp.json` from the agent and trusted project.
    pub load_config: Option<Arc<dyn Fn(&McpStartContext) -> LoadedMcpConfig + Send + Sync>>,
    /// Builds a server's transport. Defaults to stdio and streamable HTTP from the entry.
    pub create_transport: Option<McpTransportFactory>,
    /// The OAuth credential store. Defaults to `mcp-auth.json` in the agent directory.
    pub credentials: Option<Arc<McpOAuthCredentialStore>>,
    /// The file server log messages are appended to. Defaults to `mcp.log` in the agent directory.
    pub log_path: Option<PathBuf>,
    /// Opens the OAuth authorization URL. Defaults to the platform browser.
    pub open_url: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    /// Asks for the redirect URL a browser could not deliver to loopback.
    pub prompt_for_redirect_url: Option<RedirectUrlPrompt>,
    /// How long the first prompt waits for `direct` servers. Default: 10 seconds.
    pub startup_wait_ms: Option<u64>,
    /// The client version the handshake reports.
    pub client_version: Option<String>,
    /// The current token of a dpi provider, for servers with `auth.provider`.
    pub provider_token: Option<ProviderTokenReader>,
}

impl std::fmt::Debug for McpExtensionOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpExtensionOptions")
            .field("startup_wait_ms", &self.startup_wait_ms)
            .field("log_path", &self.log_path)
            .finish_non_exhaustive()
    }
}

/// A promise a caller can await, and one that a later attempt can replace.
///
/// The original stores `Promise`s on the server record; a Rust future cannot be awaited twice, so
/// the readiness is a flag plus a `Notify`, which any number of waiters may await.
#[derive(Default)]
struct Ready {
    inner: Arc<ReadyInner>,
}

#[derive(Default)]
struct ReadyInner {
    settled: Mutex<bool>,
    notify: tokio::sync::Notify,
}

impl Ready {
    fn new() -> Self {
        Self::default()
    }

    /// Settles the promise; every waiter wakes.
    fn settle(&self) {
        {
            let mut settled = self
                .inner
                .settled
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *settled {
                return;
            }
            *settled = true;
        }
        self.inner.notify.notify_waiters();
    }

    /// Whether it settled already.
    fn is_settled(&self) -> bool {
        *self
            .inner
            .settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Resolves once it settles.
    async fn wait(&self) {
        loop {
            // Register before re-checking, so a settle between the two is seen.
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_settled() {
                return;
            }
            notified.await;
            if self.is_settled() {
                return;
            }
        }
    }
}

/// One configured server. Disabled servers have no connection.
struct ServerSlot {
    inner: Mutex<SlotInner>,
}

struct SlotInner {
    entry: McpServerEntry,
    connection: Option<Arc<McpServerConnection>>,
    /// For servers extensions registered: the config as registered, to detect re-registrations.
    registered_config: Option<String>,
    /// Result of the last `/mcp` action that failed, shown in the manager.
    // Ported surface for the `/mcp` manager UI, which the interactive host wires next.
    #[allow(dead_code)]
    message: Option<String>,
    /// Identifies the current connection attempt; disabling or replacing it invalidates earlier work.
    attempt: u64,
    /// Settles when the connection started for the server connected or failed.
    ready: Option<Arc<Ready>>,
    /// Cleanup of a detached connection; a replacement waits for it before opening a transport.
    closing: Option<Arc<Ready>>,
}

impl ServerSlot {
    fn new(entry: McpServerEntry, registered_config: Option<String>) -> Self {
        Self {
            inner: Mutex::new(SlotInner {
                entry,
                connection: None,
                registered_config,
                message: None,
                attempt: 0,
                ready: None,
                closing: None,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SlotInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn name(&self) -> String {
        self.lock().entry.name.clone()
    }

    fn entry(&self) -> McpServerEntry {
        self.lock().entry.clone()
    }

    fn is_enabled(&self) -> bool {
        is_enabled(&self.lock().entry)
    }

    fn connection(&self) -> Option<Arc<McpServerConnection>> {
        self.lock().connection.clone()
    }

    fn ready(&self) -> Option<Arc<Ready>> {
        self.lock().ready.clone()
    }

    fn state(&self) -> Option<ServerState> {
        self.connection().map(|connection| connection.state())
    }
}

/// What the host knows while a session runs.
#[derive(Default)]
struct HostState {
    /// The session the extension is bound to. Cleared on shutdown.
    session: Option<Arc<dyn McpSession>>,
    slots: Vec<Arc<ServerSlot>>,
    /// Servers from `mcp.json`, which take precedence over registered servers of the same name.
    configured_entries: Vec<McpServerEntry>,
    config_errors: Vec<String>,
    /// The trusted project's `mcp.json`, where `/mcp` saves project overrides of global servers.
    project_config: Option<String>,
    /// Registered servers that `mcp.json` overrides, shown in `/mcp`.
    overridden: Vec<String>,
    auto_enable_codemode: bool,
    /// Whether the "codemode tools unreachable" warning was shown since the session started.
    warned_unreachable: bool,
    /// Whether a prompt already waited for the startup connections since the session started.
    waited_for_startup: bool,
    /// The session's working directory, for stdio servers.
    session_cwd: PathBuf,
    /// The agent directory `mcp.json` is read from and `mcp.log` written to.
    agent_dir: PathBuf,
    /// dpi tool name to the `<server>\0<tool>` it was assigned to, so names stay unique and stable.
    tool_owners: HashMap<String, String>,
    /// Tool names currently offered by each server.
    server_tools: HashMap<String, HashSet<String>>,
    /// Last definition registered under each tool name, to re-register withdrawn tools as hidden.
    definitions: HashMap<String, McpToolRecord>,
    /// Exposure the resource tools were last registered with; `None` until a server has resources.
    resource_tools_exposure: Option<McpExposure>,
    /// Stored tokens of servers waiting for a sign-in, as they were when the sign-in was needed.
    tokens_at_sign_in: HashMap<String, String>,
    /// Whether the session was shut down; late work must not touch it.
    aborted: bool,
}

impl HostState {
    fn slot(&self, name: &str) -> Option<Arc<ServerSlot>> {
        self.slots
            .iter()
            .find(|slot| slot.name() == name)
            .map(Arc::clone)
    }
}

/// One registered tool, kept so it can be re-registered with another exposure.
struct McpToolRecord {
    /// The executable the session runs.
    agent: Arc<dyn AgentTool>,
    /// The exposure the tool's own definition declared.
    exposure: ToolExposure,
    /// Whether registering it activates it.
    default_active: bool,
    /// The server's namespace, as the session reports it.
    namespace: Option<String>,
    /// A one-line snippet for the prompt's tool list.
    prompt_snippet: Option<String>,
    /// Guideline bullets the prompt appends while active.
    prompt_guidelines: Vec<String>,
    /// Whether the tool reaches other tools.
    reaches_tools: bool,
}

impl McpToolRecord {
    /// The registry's view, with `exposure` overriding the declared one.
    fn session_definition(&self, exposure: SessionToolExposure) -> SessionToolDefinition {
        SessionToolDefinition {
            tool: Arc::clone(&self.agent),
            exposure,
            namespace: self.namespace.clone(),
            prompt_snippet: self.prompt_snippet.clone(),
            prompt_guidelines: self.prompt_guidelines.clone(),
            default_active: self.default_active,
            reaches_tools: self.reaches_tools,
            constrained_sampling: None,
            prepare_loadout: None,
            source: ToolSource::Extension(MCP_TOOL_SOURCE.to_owned()),
        }
    }
}

/// One row of the `/mcp` manager's menu, the original's `SelectItem`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpManagerItem {
    /// The value reported when the row is chosen.
    pub value: String,
    /// The label column.
    pub label: String,
    /// The description column.
    pub description: Option<String>,
}

/// A menu the `/mcp` manager shows, the original's `McpMenu`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpManagerMenu {
    /// The title row.
    pub title: String,
    /// Lines under the title.
    pub details: Option<String>,
    /// Lines under the details, in the error colour.
    pub error: Option<String>,
    /// The rows.
    pub items: Vec<McpManagerItem>,
    /// Shown when `items` is empty.
    pub empty: Option<String>,
    /// The row selected when the menu opens.
    pub selected: Option<String>,
    /// What the confirm key does, for the key hint.
    pub confirm_label: String,
    /// What the cancel key does, for the key hint.
    pub cancel_label: String,
}

/// Which menu of the `/mcp` manager to build, the position in `manage`'s loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpManagerView {
    /// The server list, `serversMenu`.
    Servers,
    /// One server's actions, `serverMenu`.
    Server(String),
    /// One server's tools, `showTools`.
    Tools(String),
    /// One server's exposure, `chooseExposure`.
    Exposure(String),
}

/// The exposures in the order `chooseExposure` lists them.
const MANAGER_EXPOSURES: [McpExposure; 4] = [
    McpExposure::Codemode,
    McpExposure::Deferred,
    McpExposure::Direct,
    McpExposure::Hidden,
];

/// How a server's config scope reads in the manager, `entry.scope ?? entry.source` with the
/// project override named first.
fn manager_scope_label(entry: &McpServerEntry) -> String {
    if entry.overridden_by.is_some() {
        return "global, project override".to_owned();
    }
    entry
        .scope
        .map_or_else(|| entry.source.clone(), |scope| scope.as_str().to_owned())
}

/// The first line of a tool description, as `firstLine` keeps it.
fn first_line(text: &str) -> String {
    text.split('\n')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_owned()
}

/// The MCP extension over one session, `createMcpExtension`'s state machine.
pub struct McpExtensionHost {
    options: McpExtensionOptions,
    state: Mutex<HostState>,
    /// Settles when the session shuts down, so a wait can stop.
    shutdown: Ready,
    listeners: Arc<Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>>,
    /// The next attempt token, unique per connection attempt.
    next_attempt: AtomicU64,
    /// Set once `new` has built the `Arc`, for the connection callbacks.
    self_ref: std::sync::OnceLock<Weak<McpExtensionHost>>,
}

impl McpExtensionHost {
    /// A host with no session bound, `createMcpExtension(options)`.
    #[must_use]
    pub fn new(options: McpExtensionOptions) -> Arc<Self> {
        let host = Arc::new(Self {
            options,
            state: Mutex::new(HostState {
                auto_enable_codemode: true,
                ..HostState::default()
            }),
            shutdown: Ready::new(),
            listeners: Arc::new(Mutex::new(Vec::new())),
            next_attempt: AtomicU64::new(1),
            self_ref: std::sync::OnceLock::new(),
        });
        let _ = host.self_ref.set(Arc::downgrade(&host));
        host
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HostState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn session(&self) -> Option<Arc<dyn McpSession>> {
        self.lock().session.clone()
    }

    /// Calls every change listener, which is `emitChange`.
    fn emit_change(&self) {
        let listeners = self
            .listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for listener in listeners {
            listener();
        }
    }

    /// Subscribes to state changes, as the manager's menu does. The returned closure unsubscribes.
    pub fn subscribe(
        &self,
        listener: Arc<dyn Fn() + Send + Sync>,
    ) -> impl Fn() + Send + Sync + use<> {
        let listeners = Arc::clone(&self.listeners);
        listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::clone(&listener));
        move || {
            let mut listeners = listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(index) = listeners
                .iter()
                .position(|existing| Arc::ptr_eq(existing, &listener))
            {
                listeners.remove(index);
            }
        }
    }

    // ---------------------------------------------------------------------------------------
    // Session lifecycle
    // ---------------------------------------------------------------------------------------

    /// Binds a session and starts the configured servers, the original's `session_start` handler.
    pub fn session_start(self: &Arc<Self>, ctx: &McpStartContext, session: Arc<dyn McpSession>) {
        let loaded = match &self.options.load_config {
            Some(load) => load(ctx),
            None => load_mcp_config(&McpConfigLoadOptions {
                agent_dir: ctx.agent_dir.clone(),
                cwd: ctx.cwd.clone(),
                project_trusted: ctx.project_trusted,
            }),
        };
        // The session is bound *before* the registered servers are read, which is the original's
        // order (`this.session = session` opens `sessionStart`). `registeredServers()` asks the
        // session for `getMcpServers()`, so binding it afterwards made the first `session_start`
        // answer nothing: a server an extension registered got no slot and never connected.
        self.lock().session = Some(Arc::clone(&session));
        let registered = self.registered_servers(&loaded.servers);
        {
            let mut state = self.lock();
            state.session = Some(Arc::clone(&session));
            state.config_errors = loaded.errors;
            state.project_config = loaded.project_config;
            state.auto_enable_codemode = loaded.auto_enable_codemode.unwrap_or(true);
            state.warned_unreachable = false;
            state.waited_for_startup = false;
            state.session_cwd = ctx.cwd.clone();
            state.agent_dir = ctx.agent_dir.clone();
            state.aborted = false;
            state.overridden = registered.overridden;
            state.configured_entries = loaded.servers;
            state.slots = state
                .configured_entries
                .iter()
                .map(|entry| Arc::new(ServerSlot::new(entry.clone(), None)))
                .chain(
                    registered
                        .servers
                        .into_iter()
                        .map(|(entry, config)| Arc::new(ServerSlot::new(entry, Some(config)))),
                )
                .collect();
        }
        self.emit_change();
        self.ensure_discovery_active(&session);
        let enabled: Vec<Arc<ServerSlot>> = self
            .lock()
            .slots
            .iter()
            .filter(|slot| slot.is_enabled())
            .cloned()
            .collect();
        if enabled.is_empty() {
            self.report_problems(&session, None);
            return;
        }
        // The handshake runs in the background, so the first render happens before it and a slow
        // server never delays session start. The slots are armed *here*, synchronously: each one's
        // readiness handle is what `wait_for_direct_servers` waits on, and creating it inside the
        // spawned task made that wait see no handle at all and return immediately - the first prompt
        // then went out before a `direct` server's tools existed.
        for slot in &enabled {
            self.start_connection(slot, None);
        }
        let host = Arc::clone(self);
        tokio::spawn(async move {
            if !host.lock().aborted {
                host.report_problems(&session, None);
            }
        });
    }

    /// The servers extensions registered, except names `mcp.json` defines, which take precedence.
    fn registered_servers(&self, configured: &[McpServerEntry]) -> RegisteredServers {
        let session = self.session();
        let mut servers = Vec::new();
        let mut overridden = Vec::new();
        let Some(session) = session else {
            return RegisteredServers {
                servers,
                overridden,
            };
        };
        for registered in session.get_mcp_servers() {
            let clash = configured
                .iter()
                .find(|entry| mcp_namespace(&entry.name) == mcp_namespace(&registered.name));
            match clash {
                Some(entry) => overridden.push(format!(
                    "\"{}\" registered by {} is overridden by \"{}\" in {}",
                    registered.name, registered.extension_path, entry.name, entry.source
                )),
                None => {
                    let config = registered.config.as_object().clone();
                    servers.push((
                        McpServerEntry {
                            name: registered.name,
                            config: registered.config,
                            source: registered.extension_path,
                            scope: Some(McpConfigScope::Extension),
                            overridden_by: None,
                        },
                        serde_json::to_string(&JsonValue::Object(config)).unwrap_or_default(),
                    ));
                }
            }
        }
        RegisteredServers {
            servers,
            overridden,
        }
    }

    fn credentials(&self) -> Arc<McpOAuthCredentialStore> {
        static SHARED: Mutex<Option<Arc<McpOAuthCredentialStore>>> = Mutex::new(None);
        if let Some(credentials) = &self.options.credentials {
            return Arc::clone(credentials);
        }
        let mut shared = SHARED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(
            shared.get_or_insert_with(|| {
                Arc::new(McpOAuthCredentialStore::new(&self.lock().agent_dir))
            }),
        )
    }

    fn server_log(&self) -> Arc<McpServerLog> {
        let path = match &self.options.log_path {
            Some(path) => path.clone(),
            None => self.lock().agent_dir.join("mcp.log"),
        };
        Arc::new(McpServerLog::new(path))
    }

    /// Creates the server's connection.
    fn create_connection(
        self: &Arc<Self>,
        slot: &Arc<ServerSlot>,
        is_current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Arc<McpServerConnection> {
        let state = self.lock();
        let cwd = state.session_cwd.clone();
        let aborted = state.aborted;
        drop(state);
        let entry = slot.entry();
        let create_transport = self.options.create_transport.clone().unwrap_or_else(|| {
            Arc::new(|entry: &McpServerEntry, cwd: &std::path::Path, auth| {
                create_default_transport(entry, cwd, auth)
            }) as McpTransportFactory
        });
        let credentials = self.credentials();
        let log = self.server_log();
        let weak = self.self_ref.get().cloned().unwrap_or_default();
        let tools_weak = weak.clone();
        let tools_current = Arc::new(is_current);
        let current_for_tools = Arc::clone(&tools_current);
        let on_tools = Arc::new(move |connection: &McpServerConnection| {
            if !current_for_tools() {
                return;
            }
            let Some(host) = tools_weak.upgrade() else {
                return;
            };
            let Some(session) = host.session() else {
                return;
            };
            host.register_tools(&session, connection);
        });
        let change_weak = weak;
        let change_current = Arc::clone(&tools_current);
        let on_change = Arc::new(move |connection: &McpServerConnection| {
            if !change_current() {
                let Some(host) = change_weak.upgrade() else {
                    return;
                };
                host.lock().tokens_at_sign_in.remove(connection.name());
                return;
            }
            if let Some(host) = change_weak.upgrade() {
                host.on_connection_change(connection);
            }
        });
        let connection = McpServerConnection::new(McpServerConnectionOptions {
            entry,
            cwd,
            client_version: self
                .options
                .client_version
                .clone()
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned()),
            create_transport,
            credentials,
            provider_token: self.options.provider_token.clone(),
            callbacks: McpServerConnectionCallbacks {
                on_tools,
                on_change: Some(on_change),
                log: Some(log),
            },
        });
        // Even an attempt that the session ended before it started records its connection, so a
        // late `getClient` reports the state instead of "still starting".
        let _ = aborted;
        slot.lock().connection = Some(Arc::clone(&connection));
        self.emit_change();
        connection
    }

    /// Connects the server in the background; `slot.ready` settles when it did.
    fn start_connection(self: &Arc<Self>, slot: &Arc<ServerSlot>, after: Option<Arc<Ready>>) {
        let attempt = self.next_attempt.fetch_add(1, Ordering::SeqCst);
        let ready = Arc::new(Ready::new());
        {
            let mut inner = slot.lock();
            inner.attempt = attempt;
            inner.ready = Some(Arc::clone(&ready));
        }
        let host = Arc::clone(self);
        let slot_for_task = Arc::clone(slot);
        tokio::spawn(async move {
            if let Some(after) = after {
                after.wait().await;
            }
            if !host.is_current(&slot_for_task, attempt) {
                ready.settle();
                return;
            }
            let is_current = {
                let host = Arc::clone(&host);
                let slot = Arc::clone(&slot_for_task);
                move || host.is_current(&slot, attempt)
            };
            let connection = host.create_connection(&slot_for_task, is_current);
            if !host.is_current(&slot_for_task, attempt) {
                ready.settle();
                return;
            }
            let _ = connection.get_client().await;
            ready.settle();
        });
    }

    /// Whether an attempt is still the one that owns the server.
    fn is_current(&self, slot: &Arc<ServerSlot>, attempt: u64) -> bool {
        let state = self.lock();
        if state.aborted {
            return false;
        }
        if !state
            .slots
            .iter()
            .any(|existing| Arc::ptr_eq(existing, slot))
        {
            return false;
        }
        let inner = slot.lock();
        inner.attempt == attempt && is_enabled(&inner.entry)
    }

    /// Waits for the latest connection attempts, including ones queued while waiting.
    async fn wait_for_servers(&self, waiting: &[Arc<ServerSlot>]) {
        loop {
            let ready: Vec<(Arc<ServerSlot>, Arc<Ready>)> = waiting
                .iter()
                .filter(|slot| slot.is_enabled())
                .filter_map(|slot| slot.ready().map(|ready| (Arc::clone(slot), ready)))
                .collect();
            if ready.is_empty() {
                return;
            }
            let all = async {
                for (_, ready) in &ready {
                    ready.wait().await;
                }
            };
            tokio::select! {
                () = all => {}
                () = self.shutdown.wait() => return,
            }
            let changed = ready.iter().any(|(slot, waited)| {
                slot.ready()
                    .is_some_and(|current| !Arc::ptr_eq(&current, waited))
            });
            if !changed || self.lock().aborted {
                return;
            }
        }
    }

    /// Stops every connection and forgets the session, the original's `session_shutdown` handler.
    pub async fn session_shutdown(&self) {
        let closing: Vec<Arc<McpServerConnection>>;
        {
            let mut state = self.lock();
            state.aborted = true;
            state.session = None;
            closing = state
                .slots
                .iter()
                .filter_map(|slot| slot.connection())
                .collect();
            state.slots.clear();
            state.server_tools.clear();
            state.definitions.clear();
            state.tool_owners.clear();
            state.resource_tools_exposure = None;
        }
        self.shutdown.settle();
        self.emit_change();
        // Nothing new can start: `is_current` answers false once aborted.
        self.lock().tokens_at_sign_in.clear();
        // The children and transports are closed rather than dropped: a stdio server's child process
        // outlives a dropped handle, which would leak one process per session.
        for connection in closing {
            connection.close().await;
        }
    }

    // ---------------------------------------------------------------------------------------
    // Tool registration
    // ---------------------------------------------------------------------------------------

    /// Registers the tools a connection offers, `registerTools`.
    fn register_tools(&self, session: &Arc<dyn McpSession>, connection: &McpServerConnection) {
        let server = connection.name().to_owned();
        let entry = self
            .lock()
            .slot(&server)
            .map(|slot| slot.entry())
            .unwrap_or_else(|| connection.entry().clone());
        let description = entry
            .config
            .as_object()
            .get("description")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        let namespace = ToolNamespace {
            name: mcp_namespace(&server),
            // `describeNamespace("docs")` finds `mcp__docs`.
            aliases: vec![server.clone()],
            description,
            instructions: connection.instructions(),
        };
        let tools = connection.tools();
        let previous = self
            .lock()
            .server_tools
            .get(&server)
            .cloned()
            .unwrap_or_default();
        let mut current: HashSet<String> = HashSet::new();
        // Like Codex, all tools whose names sanitize to the same name get the hash suffix, so which
        // one keeps the plain name does not depend on the order of the list.
        let distinct: Vec<String> = {
            let mut seen = HashSet::new();
            tools
                .iter()
                .map(|tool| tool.name().to_owned())
                .filter(|name| seen.insert(name.clone()))
                .collect()
        };
        let plain: Vec<String> = distinct
            .iter()
            .map(|tool| create_mcp_tool_name(&server, tool, |_| false))
            .collect();
        let timeout_ms = connection.timeout_ms();
        let weak = self.self_ref.get().cloned().unwrap_or_default();
        for tool in &tools {
            let owner = format!("{server}\0{}", tool.name());
            let name = {
                let state = self.lock();
                create_mcp_tool_name(&server, tool.name(), |candidate| {
                    let taken_by_other = state
                        .tool_owners
                        .get(candidate)
                        .is_some_and(|existing| existing != &owner);
                    taken_by_other
                        || current.contains(candidate)
                        || plain.iter().filter(|entry| *entry == candidate).count() > 1
                })
            };
            {
                let mut state = self.lock();
                state.tool_owners.insert(name.clone(), owner);
            }
            current.insert(name.clone());
            let tool_name = tool.name().to_owned();
            let get_client = {
                let host: Weak<McpExtensionHost> = weak.clone();
                let server = server.clone();
                let tool_name = tool_name.clone();
                Arc::new(move || {
                    let host = host.clone();
                    let server = server.clone();
                    let tool_name = tool_name.clone();
                    Box::pin(async move { resolve_client(&host, &server, &tool_name).await })
                        as std::pin::Pin<
                            Box<
                                dyn std::future::Future<
                                        Output = Result<Arc<dyn McpToolCaller>, String>,
                                    > + Send,
                            >,
                        >
                })
            };
            let readable_resources = {
                let host = weak.clone();
                let server = server.clone();
                Arc::new(move || {
                    host.upgrade().is_some_and(|host| {
                        host.resource_servers()
                            .iter()
                            .any(|connection| connection.name() == server)
                    })
                }) as Arc<dyn Fn() -> bool + Send + Sync>
            };
            let definition = create_mcp_tool_definition(McpToolDefinitionOptions {
                server: server.clone(),
                tool: tool.clone(),
                name: name.clone(),
                exposure: get_mcp_tool_exposure(&entry.config, &tool_name),
                namespace: namespace.clone(),
                timeout_ms,
                get_client,
                readable_resources: Some(readable_resources),
            });
            let record = McpToolRecord {
                exposure: definition.definition.exposure,
                default_active: definition.definition.activates_on_registration(),
                namespace: definition
                    .definition
                    .namespace
                    .as_ref()
                    .map(|namespace| namespace.name.clone()),
                prompt_snippet: definition.definition.prompt_snippet.clone(),
                prompt_guidelines: definition.definition.prompt_guidelines.clone(),
                reaches_tools: definition.definition.reaches_tools.is_some(),
                agent: definition.into_agent_tool(),
            };
            session.register_tool(record.session_definition(to_session_exposure(record.exposure)));
            self.lock().definitions.insert(name, record);
        }
        self.lock()
            .server_tools
            .insert(server.clone(), current.clone());
        // Tools cannot be unregistered, so tools the server dropped are re-registered as hidden. When
        // the server offers them again they are registered with their configured exposure above.
        for name in previous {
            if current.contains(&name) {
                continue;
            }
            if let Some(record) = self.lock().definitions.get(&name) {
                session.register_tool(record.session_definition(SessionToolExposure::Hidden));
            }
        }
        self.sync_resource_tools(session);
    }

    /// Makes a disabled server's tools unreachable, `hideTools`.
    fn hide_tools(&self, session: &Arc<dyn McpSession>, server: &str) {
        let names: Vec<String> = {
            let mut state = self.lock();
            let names = state
                .server_tools
                .get(server)
                .map(|names| names.iter().cloned().collect())
                .unwrap_or_default();
            state.server_tools.insert(server.to_owned(), HashSet::new());
            names
        };
        for name in names {
            let record = self
                .lock()
                .definitions
                .get(&name)
                .map(|record| record.session_definition(SessionToolExposure::Hidden));
            if let Some(definition) = record {
                session.register_tool(definition);
            }
        }
        self.sync_resource_tools(session);
    }

    /// Every connection currently usable, `connections()`.
    // Ported surface for the `/mcp` manager UI, which the interactive host wires next.
    #[allow(dead_code)]
    fn connections(&self) -> Vec<Arc<McpServerConnection>> {
        self.lock()
            .slots
            .iter()
            .filter_map(|slot| slot.connection())
            .collect()
    }

    /// Enabled servers with resources whose exposure is not `hidden`.
    fn servers_with_resources(&self) -> Vec<Arc<ServerSlot>> {
        self.lock()
            .slots
            .iter()
            .filter(|slot| {
                slot.connection()
                    .is_some_and(|connection| connection.has_resources())
                    && slot.is_enabled()
                    && exposure_of(&slot.entry()) != McpExposure::Hidden
            })
            .cloned()
            .collect()
    }

    fn resource_servers(&self) -> Vec<Arc<dyn McpResourceServer>> {
        self.servers_with_resources()
            .iter()
            .filter_map(|slot| slot.connection())
            .map(|connection| connection as Arc<dyn McpResourceServer>)
            .collect()
    }

    /// Registers the resource tools with the widest exposure of the servers they reach.
    fn sync_resource_tools(&self, session: &Arc<dyn McpSession>) {
        let exposures: Vec<McpExposure> = self
            .servers_with_resources()
            .iter()
            .map(|slot| exposure_of(&slot.entry()))
            .collect();
        let exposure = [
            McpExposure::Direct,
            McpExposure::Codemode,
            McpExposure::Deferred,
        ]
        .into_iter()
        .find(|candidate| exposures.contains(candidate));
        let next = exposure.unwrap_or(McpExposure::Hidden);
        {
            let state = self.lock();
            if state.resource_tools_exposure == Some(next)
                || (state.resource_tools_exposure.is_none() && next == McpExposure::Hidden)
            {
                return;
            }
        }
        let was_direct = self.lock().resource_tools_exposure == Some(McpExposure::Direct);
        self.lock().resource_tools_exposure = Some(next);
        let weak = self.self_ref.get().cloned().unwrap_or_default();
        let definitions = create_mcp_resource_tool_definitions(McpResourceToolOptions {
            exposure: next,
            servers: Arc::new(move || {
                weak.upgrade()
                    .map(|host| host.resource_servers())
                    .unwrap_or_default()
            }),
        });
        let names: Vec<String> = definitions
            .iter()
            .map(|definition| definition.definition.name.clone())
            .collect();
        for definition in definitions {
            let name = definition.definition.name.clone();
            let record = McpToolRecord {
                exposure: definition.definition.exposure,
                default_active: definition.definition.activates_on_registration(),
                namespace: definition
                    .definition
                    .namespace
                    .as_ref()
                    .map(|namespace| namespace.name.clone()),
                prompt_snippet: definition.definition.prompt_snippet.clone(),
                prompt_guidelines: definition.definition.prompt_guidelines.clone(),
                reaches_tools: definition.definition.reaches_tools.is_some(),
                agent: definition.into_agent_tool(),
            };
            session.register_tool(record.session_definition(to_session_exposure(record.exposure)));
            self.lock().definitions.insert(name, record);
        }
        if was_direct {
            let active: Vec<String> = session
                .get_active_tools()
                .into_iter()
                .filter(|name| !names.contains(name))
                .collect();
            session.set_active_tools(&active);
        }
    }

    /// Activates codemode or `tool_search` when the configured exposures need one, `ensureDiscoveryActive`.
    fn ensure_discovery_active(&self, session: &Arc<dyn McpSession>) {
        let exposures: Vec<McpExposure> = {
            let state = self.lock();
            state
                .slots
                .iter()
                .filter(|slot| slot.is_enabled())
                .flat_map(|slot| configured_exposures(&slot.entry()))
                .collect()
        };
        let needs_codemode = exposures.contains(&McpExposure::Codemode);
        let needs_tool_search = exposures.contains(&McpExposure::Deferred);
        if !needs_codemode && !needs_tool_search {
            return;
        }
        // Only a tool of these names that declares `reachesTools` can reach MCP tools; another
        // extension's tool of the same name without it is never activated.
        let tools = session.all_tools();
        let has_reaching_tool = |name: &str| {
            tools
                .iter()
                .any(|tool| tool.name == name && tool.reaches_tools)
        };
        let has_codemode = has_reaching_tool(CODEMODE_TOOL_NAME);
        let has_tool_search = has_reaching_tool(TOOL_SEARCH_TOOL_NAME);
        let active = session.get_active_tools();
        let mut activate: Vec<String> = Vec::new();
        let auto_codemode = self.lock().auto_enable_codemode;
        if needs_codemode
            && has_codemode
            && auto_codemode
            && !active.iter().any(|name| name == CODEMODE_TOOL_NAME)
        {
            activate.push(CODEMODE_TOOL_NAME.to_owned());
        }
        if needs_tool_search
            && has_tool_search
            && !active.iter().any(|name| name == TOOL_SEARCH_TOOL_NAME)
        {
            activate.push(TOOL_SEARCH_TOOL_NAME.to_owned());
        }
        if !activate.is_empty() {
            let mut next = active.clone();
            next.extend(activate.iter().cloned());
            session.set_active_tools(&next);
        }
        let reachable: Vec<&String> = active
            .iter()
            .chain(activate.iter())
            .filter(|name| {
                name.as_str() == CODEMODE_TOOL_NAME || name.as_str() == TOOL_SEARCH_TOOL_NAME
            })
            .collect();
        let piece = |name: &str, present: bool| {
            present && reachable.iter().any(|active| active.as_str() == name)
        };
        if piece(CODEMODE_TOOL_NAME, has_codemode) || piece(TOOL_SEARCH_TOOL_NAME, has_tool_search)
        {
            return;
        }
        {
            let mut state = self.lock();
            if state.warned_unreachable {
                return;
            }
            state.warned_unreachable = true;
        }
        let reason = if needs_codemode && has_codemode && !auto_codemode {
            " (autoEnableCodemode is false)"
        } else {
            ""
        };
        session.notify(
            &format!(
                "MCP tools are only reachable from the codemode or tool_search tool, but neither is \
                 active{reason}; they cannot be called."
            ),
            NotifyLevel::Warning,
        );
    }

    // ---------------------------------------------------------------------------------------
    // Connection state
    // ---------------------------------------------------------------------------------------

    /// Records that a connection's state changed and tells the listeners.
    fn on_connection_change(&self, connection: &McpServerConnection) {
        let server = connection.name().to_owned();
        let url = connection.oauth_url();
        {
            let mut state = self.lock();
            if connection.state() != ServerState::NeedsAuth {
                state.tokens_at_sign_in.remove(&server);
            } else if let std::collections::hash_map::Entry::Vacant(vacant) =
                state.tokens_at_sign_in.entry(server)
            {
                let snapshot = match (&url, self.options.credentials.as_ref()) {
                    (Some(url), Some(credentials)) => credentials
                        .tokens(vacant.key(), url)
                        .map(|tokens| format!("{tokens:?}"))
                        .unwrap_or_else(|| "null".to_owned()),
                    _ => "null".to_owned(),
                };
                vacant.insert(snapshot);
            }
        }
        self.emit_change();
    }

    /// One message for everything that needs the user after startup, `reportProblems`.
    fn report_problems(&self, session: &Arc<dyn McpSession>, only: Option<&[Arc<ServerSlot>]>) {
        let mut lines: Vec<String> = Vec::new();
        let state = self.lock();
        if only.is_none() {
            lines.extend(
                state
                    .config_errors
                    .iter()
                    .map(|error| format!("config: {error}")),
            );
        }
        let slots: Vec<Arc<ServerSlot>> = match only {
            Some(slots) => slots.to_vec(),
            None => state.slots.clone(),
        };
        drop(state);
        for slot in slots {
            let state = slot.state();
            if matches!(
                state,
                Some(ServerState::NeedsAuth) | Some(ServerState::Failed)
            ) {
                lines.push(format!("{}: {}", slot.name(), describe_state(&slot, true)));
            }
        }
        if lines.is_empty() {
            return;
        }
        let body = lines
            .iter()
            .map(|line| format!("  {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        session.notify(
            &format!("MCP servers need attention:\n{body}\nRun /mcp to fix."),
            NotifyLevel::Warning,
        );
    }

    /// Short state for lists and the startup report.
    fn describe(&self, slot: &ServerSlot) -> String {
        describe_state(slot, true)
    }

    // ---------------------------------------------------------------------------------------
    // Configuration edits
    // ---------------------------------------------------------------------------------------

    /// Saves a config change; returns an error message when the file could not be updated.
    fn save_config(
        &self,
        slot: &Arc<ServerSlot>,
        patch: &McpServerConfigPatch,
        in_project: bool,
    ) -> Option<String> {
        let (path, as_override, mut entry) = {
            let state = self.lock();
            let inner = slot.lock();
            let override_path = if in_project {
                state.project_config.clone()
            } else {
                inner.entry.overridden_by.clone()
            };
            let path = override_path
                .clone()
                .unwrap_or_else(|| inner.entry.source.clone());
            (path, override_path.is_some(), inner.entry.clone())
        };
        if entry.scope != Some(McpConfigScope::Extension) {
            if let Err(error) = update_mcp_server_config(
                std::path::Path::new(&path),
                &entry.name,
                patch,
                as_override,
            ) {
                return Some(format!("Could not update {path}: {error}"));
            }
        }
        entry.overridden_by = as_override.then(|| path.clone());
        entry.config = apply_patch(&entry.config, patch);
        slot.lock().entry = entry;
        None
    }

    /// Turns a server on or off. Connection errors show in the state rather than the answer.
    pub async fn set_enabled(
        self: &Arc<Self>,
        server: &str,
        enabled: bool,
        in_project: bool,
    ) -> Option<String> {
        let slot = self.lock().slot(server)?;
        if let Some(failed) = self.save_config(
            &slot,
            &McpServerConfigPatch {
                enabled: Some(enabled),
                exposure: None,
            },
            in_project,
        ) {
            return Some(failed);
        }
        let session = self.session()?;
        if !enabled {
            let connection = slot.lock().connection.take();
            let ready = slot.lock().ready.clone();
            let closing = Arc::new(Ready::new());
            slot.lock().closing = Some(Arc::clone(&closing));
            self.hide_tools(&session, &slot.name());
            self.emit_change();
            tokio::spawn(async move {
                if let Some(ready) = ready {
                    ready.wait().await;
                }
                if let Some(connection) = connection {
                    connection.close().await;
                }
                closing.settle();
            });
            return None;
        }
        let after = slot.lock().closing.clone();
        self.start_connection(&slot, after);
        None
    }

    /// Changes how a server's tools reach the model, `/mcp`'s Exposure action.
    pub fn set_exposure(&self, server: &str, exposure: McpExposure) -> Option<String> {
        let slot = self.lock().slot(server)?;
        if let Some(failed) = self.save_config(
            &slot,
            &McpServerConfigPatch {
                enabled: None,
                exposure: Some(exposure),
            },
            false,
        ) {
            return Some(failed);
        }
        let session = self.session()?;
        if let Some(connection) = slot.connection() {
            if connection.state() == ServerState::Connected {
                self.register_tools(&session, &connection);
            }
        }
        self.sync_resource_tools(&session);
        // Tools no longer exposed directly leave the declared set.
        let indirect: HashSet<String> = session
            .all_tools()
            .into_iter()
            .filter(|tool| !tool.exposure.is_declarable())
            .map(|tool| tool.name)
            .collect();
        let owned = self
            .lock()
            .server_tools
            .get(server)
            .cloned()
            .unwrap_or_default();
        let active: Vec<String> = session
            .get_active_tools()
            .into_iter()
            .filter(|name| !owned.contains(name) || !indirect.contains(name))
            .collect();
        session.set_active_tools(&active);
        self.emit_change();
        None
    }

    /// Reconnects a server, waiting for a reconnect that is already in flight.
    pub async fn reconnect(&self, server: &str) -> Option<String> {
        let slot = self.lock().slot(server)?;
        let connection = slot.connection()?;
        let previous = slot.ready();
        let ready = Arc::new(Ready::new());
        slot.lock().ready = Some(Arc::clone(&ready));
        if let Some(previous) = previous {
            previous.wait().await;
        }
        let outcome = connection.reconnect().await;
        ready.settle();
        outcome.err().map(|error| error.message())
    }

    // ---------------------------------------------------------------------------------------
    // Session events
    // ---------------------------------------------------------------------------------------

    /// The `mcp_servers` section for the current state, `renderServersSection(servers)`.
    #[must_use]
    pub fn servers_section(&self) -> Option<String> {
        let state = self.lock();
        let listings: Vec<OwnedListing> = state
            .slots
            .iter()
            .map(|slot| OwnedListing {
                entry: slot.entry(),
                instructions: slot
                    .connection()
                    .and_then(|connection| connection.instructions()),
            })
            .collect();
        drop(state);
        let borrowed: Vec<McpServerListing<'_>> = listings
            .iter()
            .map(|listing| McpServerListing {
                entry: &listing.entry,
                instructions: listing.instructions.as_deref(),
            })
            .collect();
        render_servers_section(&borrowed)
    }

    /// Waits for the servers with `direct` tools before the first prompt, at most `startup_wait_ms`.
    ///
    /// Answers whether every such server settled; `false` means the wait timed out.
    pub async fn wait_for_direct_servers(&self) -> bool {
        {
            let mut state = self.lock();
            if state.waited_for_startup {
                return true;
            }
            state.waited_for_startup = true;
        }
        let ready: Vec<Arc<Ready>> = self
            .lock()
            .slots
            .iter()
            .filter(|slot| slot.is_enabled() && has_direct_tools(&slot.entry()))
            .filter_map(|slot| slot.ready())
            .collect();
        if ready.is_empty() {
            return true;
        }
        let wait_ms = self
            .options
            .startup_wait_ms
            .unwrap_or(DEFAULT_STARTUP_WAIT_MS);
        let all = async {
            for ready in &ready {
                ready.wait().await;
            }
        };
        tokio::time::timeout(Duration::from_millis(wait_ms), all)
            .await
            .is_ok()
    }

    /// The `tool_call` handler: waits for the servers the tool may reach.
    pub async fn tool_call(&self, tool_name: &str, input: &JsonValue) {
        let _ = input;
        let Some(session) = self.session() else {
            return;
        };
        let tool = session
            .all_tools()
            .into_iter()
            .find(|candidate| candidate.name == tool_name);
        let Some(tool) = tool else {
            return;
        };
        let ready_servers: Vec<Arc<ServerSlot>> = self
            .lock()
            .slots
            .iter()
            .filter(|slot| slot.is_enabled() && slot.ready().is_some())
            .cloned()
            .collect();
        if ready_servers.is_empty() {
            return;
        }
        let waiting: Vec<Arc<ServerSlot>> = if tool.reaches_tools {
            // `reachesTools` is not carried on `ToolInfo`, so every server is waited for; see the
            // module note.
            ready_servers
        } else if RESOURCE_TOOL_NAMES.contains(&tool_name) {
            ready_servers
        } else {
            let owner = self
                .lock()
                .tool_owners
                .get(tool_name)
                .and_then(|owner| owner.split('\0').next().map(str::to_owned));
            match owner {
                Some(owner) => ready_servers
                    .into_iter()
                    .filter(|slot| slot.name() == owner)
                    .collect(),
                None => Vec::new(),
            }
        };
        self.wait_for_servers(&waiting).await;
    }

    /// The `turn_start` handler: reconnects servers whose credentials appeared since a sign-in.
    pub async fn turn_start(&self) {
        let signed_in: Vec<Arc<ServerSlot>> = {
            let state = self.lock();
            state
                .tokens_at_sign_in
                .keys()
                .filter_map(|server| state.slot(server))
                .collect()
        };
        if signed_in.is_empty() {
            return;
        }
        let mut reconnected = Vec::new();
        for slot in signed_in {
            if let Some(connection) = slot.connection() {
                let name = slot.name();
                if let Some(url) = connection.oauth_url() {
                    let current = self.options.credentials.as_ref().map(|credentials| {
                        credentials
                            .tokens(&name, &url)
                            .map(|tokens| format!("{tokens:?}"))
                            .unwrap_or_else(|| "null".to_owned())
                    });
                    let previous = self.lock().tokens_at_sign_in.remove(&name);
                    if current.is_some() && current != previous {
                        reconnected.push(connection);
                    }
                }
            }
        }
        for connection in reconnected {
            let _ = connection.reconnect().await;
        }
        if let Some(session) = self.session() {
            self.ensure_discovery_active(&session);
        }
    }

    /// The `mcp_servers_change` handler: servers registered or unregistered mid-session.
    pub async fn mcp_servers_change(self: &Arc<Self>) {
        let configured = self.lock().configured_entries.clone();
        let registered = self.registered_servers(&configured);
        let overridden = registered.overridden;
        let next: HashMap<String, (McpServerEntry, String)> = registered
            .servers
            .into_iter()
            .map(|(entry, config)| (entry.name.clone(), (entry, config)))
            .collect();
        let (removed, added, session) = {
            let mut state = self.lock();
            let session = state.session.clone();
            let removed: Vec<Arc<ServerSlot>> = state
                .slots
                .iter()
                .filter(|slot| {
                    let inner = slot.lock();
                    inner.entry.scope == Some(McpConfigScope::Extension)
                        && next
                            .get(&inner.entry.name)
                            .map(|(_, config)| Some(config) != inner.registered_config.as_ref())
                            .unwrap_or(true)
                })
                .cloned()
                .collect();
            state
                .slots
                .retain(|slot| !removed.iter().any(|removed| Arc::ptr_eq(removed, slot)));
            let added: Vec<Arc<ServerSlot>> = next
                .into_iter()
                .filter(|(name, _)| !state.slots.iter().any(|slot| slot.name() == *name))
                .map(|(_, (entry, config))| Arc::new(ServerSlot::new(entry, Some(config))))
                .collect();
            state.slots.extend(added.iter().cloned());
            state.overridden = overridden;
            (removed, added, session)
        };
        let Some(session) = session else {
            return;
        };
        for slot in &removed {
            self.hide_tools(&session, &slot.name());
        }
        self.emit_change();
        self.ensure_discovery_active(&session);
        for slot in &removed {
            if let Some(connection) = slot.connection() {
                connection.close().await;
            }
        }
        if self.lock().aborted {
            return;
        }
        let connecting: Vec<Arc<ServerSlot>> =
            added.into_iter().filter(|slot| slot.is_enabled()).collect();
        if connecting.is_empty() {
            return;
        }
        for slot in &connecting {
            self.start_connection(slot, None);
        }
        for slot in &connecting {
            if let Some(ready) = slot.ready() {
                ready.wait().await;
            }
        }
        if self.lock().aborted {
            for slot in &connecting {
                if let Some(connection) = slot.connection() {
                    connection.close().await;
                }
            }
            return;
        }
        self.report_problems(&session, Some(&connecting));
    }

    /// Routes one extension event to the handler it names, so a host needs one call.
    pub async fn on_extension_event(
        self: &Arc<Self>,
        event: &ExtensionEvent,
        _host: &dyn ExtensionHost,
    ) {
        match event {
            ExtensionEvent::ToolCall {
                tool_name, input, ..
            } => self.tool_call(tool_name, input).await,
            ExtensionEvent::TurnStart => self.turn_start().await,
            ExtensionEvent::McpServersChange { .. } => self.mcp_servers_change().await,
            ExtensionEvent::SessionShutdown { .. } => self.session_shutdown().await,
            _ => {}
        }
    }

    // ---------------------------------------------------------------------------------------
    // /mcp
    // ---------------------------------------------------------------------------------------

    /// The status text `/mcp` prints without a manager, `formatStatus`.
    #[must_use]
    pub fn status_text(&self) -> String {
        let state = self.lock();
        if state.slots.is_empty() && state.config_errors.is_empty() && state.overridden.is_empty() {
            return format!(
                "No MCP servers configured. Add them to {} or .dpi/mcp.json.",
                state.agent_dir.join("mcp.json").display()
            );
        }
        let mut lines: Vec<String> = state
            .slots
            .iter()
            .map(|slot| {
                let entry = slot.entry();
                let exposure = exposure_of(&entry);
                let connection = slot.connection();
                if connection.as_ref().map(|c| c.state()) == Some(ServerState::NeedsAuth) {
                    return format!(
                        "{}: needs sign-in, run /mcp login {} ({})",
                        entry.name,
                        entry.name,
                        exposure.as_str()
                    );
                }
                let tools = match connection.as_ref().map(|c| c.state()) {
                    Some(ServerState::Connected) => {
                        format!(
                            ", {} tools",
                            connection.as_ref().map_or(0, |c| c.tools().len())
                        )
                    }
                    _ => String::new(),
                };
                let status = if !is_enabled(&entry) {
                    "disabled".to_owned()
                } else {
                    match connection.as_ref().map(|c| c.state()) {
                        Some(ServerState::Disconnected) => {
                            "disconnected, reconnects on next call".to_owned()
                        }
                        Some(state) => state.as_str().to_owned(),
                        None => "starting".to_owned(),
                    }
                };
                let error = connection
                    .as_ref()
                    .filter(|c| c.state() != ServerState::Connected)
                    .and_then(|c| c.error())
                    .map(|error| {
                        format!(
                            "\n    {}",
                            error.split('\n').collect::<Vec<_>>().join("\n    ")
                        )
                    })
                    .unwrap_or_default();
                format!(
                    "{}: {}{} ({}){}",
                    entry.name,
                    status,
                    tools,
                    exposure.as_str(),
                    error
                )
            })
            .collect();
        for error in &state.config_errors {
            lines.push(format!("config error: {error}"));
        }
        for line in &state.overridden {
            lines.push(format!("overridden: {line}"));
        }
        lines.join("\n")
    }

    // ---------------------------------------------------------------------------------------
    // The manager (`/mcp` in the TUI)
    // ---------------------------------------------------------------------------------------

    /// One menu of the manager, `serversMenu`, `serverMenu`, `showTools` or `chooseExposure`.
    #[must_use]
    pub fn manager_menu(&self, view: &McpManagerView) -> McpManagerMenu {
        match view {
            McpManagerView::Servers => self.servers_menu(),
            McpManagerView::Server(name) => self.server_menu(name),
            McpManagerView::Tools(name) => self.tools_menu(name),
            McpManagerView::Exposure(name) => self.exposure_menu(name),
        }
    }

    /// The server list, `serversMenu`: attention first, then by name.
    fn servers_menu(&self) -> McpManagerMenu {
        let state = self.lock();
        let mut notices: Vec<String> = state
            .config_errors
            .iter()
            .map(|error| format!("config: {error}"))
            .collect();
        notices.extend(
            state
                .overridden
                .iter()
                .map(|line| format!("overridden: {line}")),
        );
        let mut slots = state.slots.clone();
        slots.sort_by(|left, right| {
            let rank = |slot: &Arc<ServerSlot>| {
                attention_rank(slot.connection().map(|c| c.state()), slot.is_enabled())
            };
            rank(left)
                .cmp(&rank(right))
                .then_with(|| left.name().to_lowercase().cmp(&right.name().to_lowercase()))
        });
        let items = slots
            .iter()
            .map(|slot| {
                let entry = slot.entry();
                McpManagerItem {
                    value: entry.name.clone(),
                    label: entry.name.clone(),
                    description: Some(format!(
                        "{} · {} · {}",
                        describe_state(slot, true),
                        exposure_of(&entry).as_str(),
                        manager_scope_label(&entry)
                    )),
                }
            })
            .collect();
        McpManagerMenu {
            title: "MCP servers".to_owned(),
            error: (!notices.is_empty()).then(|| notices.join("\n")),
            items,
            empty: Some(format!(
                "No MCP servers configured. Add them to {} or .dpi/mcp.json.",
                state.agent_dir.join("mcp.json").display()
            )),
            confirm_label: "manage".to_owned(),
            cancel_label: "close".to_owned(),
            ..McpManagerMenu::default()
        }
    }

    /// One server's actions, `serverMenu`.
    fn server_menu(&self, name: &str) -> McpManagerMenu {
        let state = self.lock();
        let Some(slot) = state.slot(name) else {
            return missing_server_menu(name);
        };
        let entry = slot.entry();
        let enabled = slot.is_enabled();
        let connection = slot.connection();
        // Where an edit goes: an extension-registered server is this session's only.
        let saved = match entry.scope {
            Some(McpConfigScope::Extension) => "for this session".to_owned(),
            _ if entry.overridden_by.is_some() => "saved to the project mcp.json".to_owned(),
            Some(scope) => format!("saved to the {} mcp.json", scope.as_str()),
            None => "saved to mcp.json".to_owned(),
        };
        // Global servers without an override can be turned on or off for the trusted project alone.
        let in_project = entry.scope == Some(McpConfigScope::Global)
            && entry.overridden_by.is_none()
            && state.project_config.is_some();
        let mut items: Vec<McpManagerItem> = Vec::new();
        let mut push = |value: &str, label: &str, description: Option<String>| {
            items.push(McpManagerItem {
                value: value.to_owned(),
                label: label.to_owned(),
                description,
            });
        };
        let connection_state = connection.as_ref().map(|connection| connection.state());
        if !enabled {
            push("enable", "Enable", Some(saved.clone()));
            if in_project {
                push(
                    "enable-project",
                    "Enable in this project",
                    Some("saved to the project mcp.json".to_owned()),
                );
            }
        } else {
            if connection_state == Some(ServerState::NeedsAuth) {
                push("signin", "Sign in", Some("opens the browser".to_owned()));
            }
            if connection_state == Some(ServerState::Connected) {
                push(
                    "tools",
                    "Tools",
                    Some(format!(
                        "{} offered",
                        connection
                            .as_ref()
                            .map_or(0, |connection| connection.tools().len())
                    )),
                );
            }
            if matches!(
                connection_state,
                Some(
                    ServerState::Failed
                        | ServerState::Disconnected
                        | ServerState::Connected
                        | ServerState::NeedsAuth
                )
            ) {
                push("reconnect", "Reconnect", None);
            }
            if connection_state == Some(ServerState::Connected)
                && connection
                    .as_ref()
                    .is_some_and(|connection| connection.oauth_url().is_some())
            {
                push(
                    "signout",
                    "Sign out",
                    Some("deletes the stored credentials".to_owned()),
                );
            }
            push(
                "exposure",
                "Exposure",
                Some(exposure_of(&entry).as_str().to_owned()),
            );
            push("disable", "Disable", Some(saved.clone()));
            if in_project {
                push(
                    "disable-project",
                    "Disable in this project",
                    Some("saved to the project mcp.json".to_owned()),
                );
            }
        }
        let scope_label = entry.scope.map_or("config", McpConfigScope::as_str);
        let mut details = vec![
            describe_transport(&entry),
            format!("{scope_label}: {}", entry.source),
        ];
        if let Some(overridden) = &entry.overridden_by {
            details.push(format!("project override: {overridden}"));
        }
        details.push(format!("State: {}", describe_state(&slot, false)));
        // The last failed action's message, then the connection's own error unless it is connected.
        let message = slot.lock().message.clone();
        let error = [
            message,
            connection
                .as_ref()
                .filter(|connection| connection.state() != ServerState::Connected)
                .and_then(|connection| connection.error()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
        McpManagerMenu {
            title: format!("MCP server {name}"),
            details: Some(details.join("\n")),
            error: (!error.is_empty()).then_some(error),
            selected: items.first().map(|item| item.value.clone()),
            items,
            confirm_label: "select".to_owned(),
            cancel_label: "back".to_owned(),
            ..McpManagerMenu::default()
        }
    }

    /// One server's tools, `showTools`.
    fn tools_menu(&self, name: &str) -> McpManagerMenu {
        let state = self.lock();
        let Some(slot) = state.slot(name) else {
            return missing_server_menu(name);
        };
        let entry = slot.entry();
        let exposure = exposure_of(&entry);
        let overridden = entry
            .config
            .as_object()
            .get("toolExposure")
            .and_then(JsonValue::as_object)
            .is_some_and(|overrides| !overrides.is_empty());
        let details = format!(
            "Exposure {}: {}{}",
            exposure.as_str(),
            if exposure == McpExposure::Hidden {
                "unreachable".to_owned()
            } else {
                exposure_description(exposure).to_owned()
            },
            if overridden {
                "\nSome tools override it with toolExposure."
            } else {
                ""
            }
        );
        let items = slot
            .connection()
            .map(|connection| connection.tools())
            .unwrap_or_default()
            .into_iter()
            .map(|tool| {
                let tool_exposure = get_mcp_tool_exposure(&entry.config, tool.name());
                let description = first_line(tool.description().unwrap_or(""));
                McpManagerItem {
                    value: tool.name().to_owned(),
                    label: tool.name().to_owned(),
                    description: Some(if tool_exposure == exposure {
                        description
                    } else {
                        format!("[{}] {description}", tool_exposure.as_str())
                    }),
                }
            })
            .collect();
        McpManagerMenu {
            title: format!("Tools of {name}"),
            details: Some(details),
            items,
            empty: Some("The server offers no tools.".to_owned()),
            confirm_label: "back".to_owned(),
            cancel_label: "back".to_owned(),
            ..McpManagerMenu::default()
        }
    }

    /// One server's exposure choices, `chooseExposure`.
    fn exposure_menu(&self, name: &str) -> McpManagerMenu {
        let state = self.lock();
        let Some(slot) = state.slot(name) else {
            return missing_server_menu(name);
        };
        let entry = slot.entry();
        let current = exposure_of(&entry);
        let details = if entry.scope == Some(McpConfigScope::Extension) {
            format!(
                "Applies to this session; the server is registered by {}.",
                entry.source
            )
        } else {
            format!(
                "Saved to {}.",
                entry
                    .overridden_by
                    .clone()
                    .unwrap_or_else(|| entry.source.clone())
            )
        };
        let items = MANAGER_EXPOSURES
            .iter()
            .map(|exposure| McpManagerItem {
                value: exposure.as_str().to_owned(),
                label: format!(
                    "{}{}",
                    if *exposure == current { "✓ " } else { "  " },
                    exposure.as_str()
                ),
                description: Some(exposure_description(*exposure).to_owned()),
            })
            .collect();
        McpManagerMenu {
            title: format!("Exposure of {name}"),
            details: Some(details),
            items,
            selected: Some(current.as_str().to_owned()),
            confirm_label: "save".to_owned(),
            cancel_label: "back".to_owned(),
            ..McpManagerMenu::default()
        }
    }

    /// Runs one manager action, `runAction`'s cases that need no dialog of their own.
    pub async fn manager_action(self: &Arc<Self>, server: &str, action: &str) {
        if let Some(exposure) = action.strip_prefix("exposure:") {
            let exposure = MANAGER_EXPOSURES
                .iter()
                .copied()
                .find(|candidate| candidate.as_str() == exposure);
            if let Some(exposure) = exposure {
                self.set_exposure(server, exposure);
            }
            return;
        }
        match action {
            "enable" | "disable" | "enable-project" | "disable-project" => {
                self.set_enabled(
                    server,
                    action.starts_with("enable"),
                    action.ends_with("-project"),
                )
                .await;
            }
            "reconnect" => {
                // Connection state and error already report failures, including a required sign-in.
                self.reconnect(server).await;
            }
            "signout" => {
                let slot = self.lock().slot(server);
                if let Some(slot) = slot {
                    self.sign_out(&slot).await;
                }
            }
            "signin" => {
                let slot = self.lock().slot(server);
                if let Some(slot) = slot {
                    let _ = self.sign_in(&slot).await;
                }
            }
            _ => {}
        }
    }

    /// Runs `/mcp <args>`, the original's command handler.
    pub async fn run_command(self: &Arc<Self>, args: &str, session: &Arc<dyn McpSession>) {
        let parts: Vec<&str> = args.split_whitespace().collect();
        let Some(action) = parts.first().copied() else {
            session.notify(&self.status_text(), NotifyLevel::Info);
            return;
        };
        if parts.len() > 2 {
            session.notify(MCP_USAGE, NotifyLevel::Warning);
            return;
        }
        let name = parts.get(1).copied();
        match action {
            "login" => {
                let Some(slot) = self.pick_server(name, session, true) else {
                    return;
                };
                match self.sign_in(&slot).await {
                    Ok(()) => session.notify(
                        &format!(
                            "Signed in to MCP server \"{}\" ({} tools).",
                            slot.name(),
                            slot.connection().map_or(0, |c| c.tools().len())
                        ),
                        NotifyLevel::Info,
                    ),
                    Err(McpSignInError::Cancelled) => {
                        session.notify("Sign-in cancelled.", NotifyLevel::Info)
                    }
                    Err(McpSignInError::Failed(message)) => {
                        session.notify(&format!("Sign-in failed: {message}"), NotifyLevel::Error)
                    }
                }
            }
            "logout" => {
                let Some(slot) = self.pick_server(name, session, true) else {
                    return;
                };
                let removed = self.sign_out(&slot).await;
                session.notify(
                    &if removed {
                        format!("Signed out of MCP server \"{}\".", slot.name())
                    } else {
                        format!("No stored credentials for MCP server \"{}\".", slot.name())
                    },
                    NotifyLevel::Info,
                );
            }
            "reconnect" => {
                let Some(slot) = self.pick_server(name, session, false) else {
                    return;
                };
                match self.reconnect(&slot.name()).await {
                    Some(failure) => session.notify(&failure, NotifyLevel::Error),
                    None => {
                        self.ensure_discovery_active(session);
                        session.notify(
                            &format!(
                                "Reconnected to MCP server \"{}\" ({}).",
                                slot.name(),
                                self.describe(&slot)
                            ),
                            NotifyLevel::Info,
                        );
                    }
                }
            }
            _ => session.notify(MCP_USAGE, NotifyLevel::Warning),
        }
    }

    /// Runs `/mcp <args>` against the host's own session.
    ///
    /// What a runner dispatch uses: the command's context has no `McpSession`, and the host already
    /// holds the session it registered the tools on, so `/mcp` and a `session_start` cannot disagree
    /// about which session they act on.
    pub async fn run_command_with_session(self: &Arc<Self>, args: &str) {
        let Some(session) = self.session() else {
            return;
        };
        self.run_command(args, &session).await;
    }

    /// Resolves the server for a subcommand.
    ///
    /// The original asks with a select dialog when the name is omitted and several servers qualify;
    /// this port names them in a notification instead, which is the honest answer for a host with no
    /// dialog.
    fn pick_server(
        &self,
        name: Option<&str>,
        session: &Arc<dyn McpSession>,
        needs_oauth: bool,
    ) -> Option<Arc<ServerSlot>> {
        let eligible: Vec<Arc<ServerSlot>> = self
            .lock()
            .slots
            .iter()
            .filter(|slot| slot.is_enabled())
            .filter(|slot| {
                if needs_oauth {
                    slot.connection()
                        .is_some_and(|connection| connection.oauth_url().is_some())
                } else {
                    slot.connection().is_some()
                }
            })
            .cloned()
            .collect();
        if let Some(name) = name {
            match eligible.iter().find(|slot| slot.name() == name).cloned() {
                Some(slot) => return Some(slot),
                None => {
                    session.notify(
                        &format!("No MCP server named \"{name}\"."),
                        NotifyLevel::Error,
                    );
                    return None;
                }
            }
        }
        match eligible.len() {
            0 => {
                session.notify(
                    if needs_oauth {
                        "No enabled MCP server uses OAuth. Only HTTP servers without an \
                         Authorization header do."
                    } else {
                        "No enabled MCP server to reconnect."
                    },
                    NotifyLevel::Info,
                );
                None
            }
            1 => eligible.into_iter().next(),
            _ => {
                let names: Vec<String> = eligible.iter().map(|slot| slot.name()).collect();
                let action = if needs_oauth { "login" } else { "reconnect" };
                session.notify(
                    &format!(
                        "More than one MCP server matches; name one of: {}. Run \"/mcp {action} \
                         <server>\".",
                        names.join(", ")
                    ),
                    NotifyLevel::Warning,
                );
                None
            }
        }
    }

    /// Signs in to a server, then reconnects, `signIn`.
    async fn sign_in(&self, slot: &Arc<ServerSlot>) -> Result<(), McpSignInError> {
        let Some(connection) = slot.connection() else {
            return Err(McpSignInError::Failed(format!(
                "MCP server \"{}\" is disabled.",
                slot.name()
            )));
        };
        let Some(url) = connection.oauth_url() else {
            return Err(McpSignInError::Failed(format!(
                "MCP server \"{}\" does not use OAuth.",
                slot.name()
            )));
        };
        let settings = connection
            .oauth_settings()
            .map_err(McpSignInError::Failed)?;
        let open_url =
            self.options.open_url.clone().unwrap_or_else(|| {
                Arc::new(|url: &str| crate::utils::open_browser::open_browser(url))
            });
        let entry = slot.entry();
        sign_in_mcp_server(McpSignInOptions {
            entry,
            url,
            settings,
            challenge: connection.challenge(),
            credentials: self.credentials(),
            open_url,
            prompt_for_redirect_url: self.options.prompt_for_redirect_url.clone(),
            timeout_ms: 300_000.0,
        })
        .await?;
        // The challenge that asked for this sign-in (for example for more scope) is answered.
        connection.clear_challenge();
        connection.reconnect().await.map_err(|error| {
            McpSignInError::Failed(format!("Signed in, but {}", error.message()))
        })?;
        Ok(())
    }

    /// Removes a server's stored credentials and disconnects, `signOut`.
    async fn sign_out(&self, slot: &Arc<ServerSlot>) -> bool {
        let Some(connection) = slot.connection() else {
            return false;
        };
        let Some(url) = connection.oauth_url() else {
            return false;
        };
        let removed = self.credentials().remove(&slot.name(), &url);
        connection.sign_out().await;
        removed
    }
}

/// The registered servers and the names `mcp.json` overrode.
struct RegisteredServers {
    servers: Vec<(McpServerEntry, String)>,
    overridden: Vec<String>,
}

/// A listing with the entries it borrows from, so the section can borrow them together.
struct OwnedListing {
    entry: McpServerEntry,
    instructions: Option<String>,
}

/// Resolves the connection a prepared call goes through, `getClient`.
async fn resolve_client(
    host: &Weak<McpExtensionHost>,
    server: &str,
    tool: &str,
) -> Result<Arc<dyn McpToolCaller>, String> {
    let Some(host) = host.upgrade() else {
        return Err(format!("MCP server \"{server}\" is disabled."));
    };
    let (slot, enabled) = {
        let state = host.lock();
        match state.slot(server) {
            Some(slot) => {
                let enabled = slot.is_enabled();
                (Some(slot), enabled)
            }
            None => (None, false),
        }
    };
    let Some(slot) = slot else {
        return Err(format!("MCP server \"{server}\" is disabled."));
    };
    if !enabled {
        return Err(format!("MCP server \"{server}\" is disabled."));
    }
    let Some(connection) = slot.connection() else {
        return Err(format!("MCP server \"{server}\" is still starting."));
    };
    let entry = slot.entry();
    if get_mcp_tool_exposure(&entry.config, tool) == McpExposure::Hidden
        || (connection.state() == ServerState::Connected
            && !connection
                .tools()
                .iter()
                .any(|offered| offered.name() == tool))
    {
        return Err(format!(
            "MCP tool \"{server}/{tool}\" is no longer available."
        ));
    }
    Ok(connection as Arc<dyn McpToolCaller>)
}

/// Applies a config patch in memory, `{ ...config, ...patch }`.
///
/// The transport is kept and the two patched fields are written straight onto the entry. It used to
/// re-run the full validator and fall back to the *unpatched* config when it refused, so a patch that
/// named a valid exposure was silently dropped and the server kept its old one. Neither field can
/// make the entry invalid - `enabled` is a boolean and `exposure` is one of the enum's own spellings -
/// so no validation pass is needed.
fn apply_patch(config: &McpServerConfig, patch: &McpServerConfigPatch) -> McpServerConfig {
    let mut object = config.as_object().clone();
    if let Some(enabled) = patch.enabled {
        object.insert("enabled", enabled);
    }
    if let Some(exposure) = patch.exposure {
        object.insert("exposure", exposure.as_str());
    }
    match config {
        McpServerConfig::Stdio(_) => McpServerConfig::Stdio(object),
        McpServerConfig::Http(_) => McpServerConfig::Http(object),
    }
}

/// A tool author's exposure as the session registry's.
fn to_session_exposure(exposure: ToolExposure) -> SessionToolExposure {
    match exposure {
        ToolExposure::Direct => SessionToolExposure::Direct,
        ToolExposure::ModelOnly => SessionToolExposure::ModelOnly,
        ToolExposure::Codemode => SessionToolExposure::Codemode,
        ToolExposure::Deferred => SessionToolExposure::Deferred,
        ToolExposure::Hidden => SessionToolExposure::Hidden,
    }
}

/// Whether the server is enabled, which is `config.enabled !== false`.
fn is_enabled(entry: &McpServerEntry) -> bool {
    entry
        .config
        .as_object()
        .get("enabled")
        .is_none_or(|enabled| enabled != &JsonValue::Bool(false))
}

/// The server's exposure, which defaults to `codemode`.
fn exposure_of(entry: &McpServerEntry) -> McpExposure {
    entry.config.exposure()
}

/// Exposures the server's tools can have, known from its config before it connects.
fn configured_exposures(entry: &McpServerEntry) -> Vec<McpExposure> {
    let mut exposures = vec![exposure_of(entry)];
    if let Some(tools) = entry
        .config
        .as_object()
        .get("toolExposure")
        .and_then(JsonValue::as_object)
    {
        for (_, exposure) in tools.iter() {
            if let Some(exposure) = exposure.as_str().and_then(McpExposure::parse) {
                if !exposures.contains(&exposure) {
                    exposures.push(exposure);
                }
            }
        }
    }
    exposures
}

/// Whether some of the server's tools are declared to the model, so the first prompt waits for them.
fn has_direct_tools(entry: &McpServerEntry) -> bool {
    configured_exposures(entry).contains(&McpExposure::Direct)
}

/// Whether some of the server's tools are reached through codemode or tool_search.
fn has_indirect_tools(entry: &McpServerEntry) -> bool {
    configured_exposures(entry)
        .iter()
        .any(|exposure| matches!(exposure, McpExposure::Codemode | McpExposure::Deferred))
}

/// The section's first line. It explains only the ways of reaching tools that the listed servers use.
fn servers_section_intro(reaches: &[&str]) -> String {
    let mut intro = "MCP servers whose tools are not declared to you.".to_owned();
    if reaches.contains(&"codemode") {
        intro.push_str(" Call the tools of `codemode` servers from codemode scripts.");
    }
    if reaches.contains(&"tool_search") {
        intro.push_str(" Load the tools of `tool_search` servers with `tool_search`.");
    }
    intro
}

/// `sliceHead(text, max - 1).trimEnd() + "…"`, the original's description cut.
fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    if max <= 1 {
        return String::new();
    }
    format!("{}…", slice_head(text, max - 1).trim_end())
}

/// What the `mcp_servers` section needs of a server.
pub struct McpServerListing<'a> {
    /// The configured server.
    pub entry: &'a McpServerEntry,
    /// The server's `initialize` instructions, which stand in for a description when it has none.
    pub instructions: Option<&'a str>,
}

/// The `mcp_servers` section: every enabled server with codemode or deferred tools, with how its
/// tools are reached and a one-line summary.
///
/// The model learns of the servers from it, since neither codemode nor tool_search lists them.
/// `None` when there are no such servers.
#[must_use]
pub fn render_servers_section(servers: &[McpServerListing<'_>]) -> Option<String> {
    let mut listed: Vec<&McpServerListing<'_>> = servers
        .iter()
        .filter(|server| is_enabled(server.entry) && has_indirect_tools(server.entry))
        .collect();
    listed.sort_by(|a, b| a.entry.name.cmp(&b.entry.name));
    if listed.is_empty() {
        return None;
    }
    let reaches: Vec<&str> = listed
        .iter()
        .map(|server| {
            if configured_exposures(server.entry).contains(&McpExposure::Codemode) {
                "codemode"
            } else {
                "tool_search"
            }
        })
        .collect();
    let intro = servers_section_intro(&reaches);
    let heads: Vec<String> = listed
        .iter()
        .enumerate()
        .map(|(index, server)| {
            format!(
                "- {} ({})",
                mcp_namespace(&server.entry.name),
                reaches[index]
            )
        })
        .collect();
    let omitted = |count: usize| -> Vec<String> {
        if count == 0 {
            Vec::new()
        } else {
            vec![format!(
                "- … {count} more server{}; find their tools with searchTools()",
                if count == 1 { "" } else { "s" }
            )]
        }
    };
    // Characters of the intro, the first `kept` server lines without descriptions, and the omission line.
    let size = |kept: usize| -> usize {
        let mut lines = vec![intro.clone()];
        lines.extend(heads.iter().take(kept).cloned());
        lines.extend(omitted(listed.len() - kept));
        lines.join("\n").len()
    };
    let mut kept = listed.len();
    while kept > 0 && size(kept) > MAX_SERVERS_SECTION_CHARS {
        kept -= 1;
    }
    // Each description also takes a ": " separator.
    let per_server = MAX_SERVERS_SECTION_CHARS
        .saturating_sub(size(kept))
        .checked_div(kept)
        .unwrap_or(0)
        .saturating_sub(2)
        .min(MAX_SERVER_DESCRIPTION_CHARS);
    let mut lines = vec![intro];
    for (index, server) in listed.iter().take(kept).enumerate() {
        let summary = if per_server > 0 {
            let description = server
                .entry
                .config
                .as_object()
                .get("description")
                .and_then(JsonValue::as_str);
            truncate(
                &mcp_server_summary(description, server.instructions),
                per_server,
            )
        } else {
            String::new()
        };
        lines.push(if summary.is_empty() {
            heads[index].clone()
        } else {
            format!("{}: {summary}", heads[index])
        });
    }
    lines.extend(omitted(listed.len() - kept));
    Some(lines.join("\n"))
}

/// Short state for lists and the startup report. `with_error` appends the first line of a failure.
fn describe_state(slot: &ServerSlot, with_error: bool) -> String {
    if !slot.is_enabled() {
        return "disabled".to_owned();
    }
    let Some(connection) = slot.connection() else {
        return "starting".to_owned();
    };
    match connection.state() {
        ServerState::NeedsAuth => "needs sign-in".to_owned(),
        ServerState::Failed => {
            if with_error {
                let error = connection
                    .error()
                    .unwrap_or_else(|| "unknown error".to_owned());
                format!("failed: {}", error.split('\n').next().unwrap_or(""))
            } else {
                "failed".to_owned()
            }
        }
        ServerState::Connected => {
            let tools = connection.tools().len();
            format!(
                "connected · {tools} tool{}{}",
                if tools == 1 { "" } else { "s" },
                if connection.has_resources() {
                    " · resources"
                } else {
                    ""
                }
            )
        }
        ServerState::Connecting => "connecting…".to_owned(),
        state => state.as_str().to_owned(),
    }
}

/// Servers that need the user first, `attentionRank`.
#[must_use]
pub fn attention_rank(state: Option<ServerState>, enabled: bool) -> u8 {
    if !enabled {
        return 5;
    }
    match state {
        Some(ServerState::NeedsAuth) => 0,
        Some(ServerState::Failed) => 1,
        Some(ServerState::Disconnected) => 2,
        Some(ServerState::Connected) => 4,
        _ => 3,
    }
}

/// The transport a server entry names, as the manager shows it, `describeTransport`.
#[must_use]
pub fn describe_transport(entry: &McpServerEntry) -> String {
    if let Some(url) = entry.config.url() {
        return url.to_owned();
    }
    let object = entry.config.as_object();
    let command = object
        .get("command")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let args: Vec<&str> = object
        .get("args")
        .and_then(JsonValue::as_array)
        .map(|args| args.iter().filter_map(JsonValue::as_str).collect())
        .unwrap_or_default();
    std::iter::once(command)
        .chain(args)
        .collect::<Vec<_>>()
        .join(" ")
}

/// `/mcp`'s argument completions, `getArgumentCompletions`.
#[must_use]
pub fn mcp_argument_completions(
    prefix: &str,
    servers: &[(String, String)],
) -> Vec<(String, String)> {
    let mut parts = prefix.split_whitespace();
    let action = parts.next().unwrap_or("");
    let server = parts.next();
    let nested = parts.next();
    if nested.is_some() {
        return Vec::new();
    }
    if server.is_none() {
        return ["login", "logout", "reconnect"]
            .into_iter()
            .filter(|item| item.starts_with(action))
            .map(|item| (format!("{item} "), item.to_owned()))
            .collect();
    }
    if !matches!(action, "login" | "logout" | "reconnect") {
        return Vec::new();
    }
    let server = server.unwrap_or("");
    servers
        .iter()
        .filter(|(name, _)| name.starts_with(server))
        .map(|(name, state)| (format!("{action} {name}"), format!("{name}  {state}")))
        .collect()
}

// Re-exported so a caller reaching MCP through the extension does not also have to name the types.
pub use crate::mcp_servers::McpServerConfig as McpServerConfigReExport;

// -------------------------------------------------------------------------------------------
// The extension the host loads
// -------------------------------------------------------------------------------------------

/// The compiled `builtin:mcp` extension: the state machine above, reachable from the runner.
///
/// The original's factory receives `dpi` and subscribes handlers; here the host adds this to its
/// runner, so `session_shutdown`, `turn_start` and `tool_call` arrive through the same dispatch a
/// scripted extension's handlers do, and `/mcp` is answered through [`Extension::call_command`].
/// The session the tools are registered on is the host's own, bound at [`McpExtensionHost::session_start`].
pub struct McpExtension {
    host: Arc<McpExtensionHost>,
}

impl McpExtension {
    /// The extension over an already-started host.
    #[must_use]
    pub fn new(host: Arc<McpExtensionHost>) -> Self {
        Self { host }
    }

    /// The state machine behind it, for a host that drives it directly.
    #[must_use]
    pub fn host(&self) -> &Arc<McpExtensionHost> {
        &self.host
    }
}

#[async_trait::async_trait]
impl Extension for McpExtension {
    fn name(&self) -> &str {
        "mcp"
    }

    fn path(&self) -> &str {
        MCP_TOOL_SOURCE
    }

    async fn on_event(
        &mut self,
        event: &ExtensionEvent,
        host: &dyn ExtensionHost,
    ) -> Result<ExtensionReply, ExtensionError> {
        self.host.on_extension_event(event, host).await;
        Ok(ExtensionReply::None)
    }

    async fn call_command(
        &mut self,
        name: &str,
        args: &str,
    ) -> Option<Result<JsonValue, ExtensionError>> {
        if name != "mcp" {
            return None;
        }
        self.host.run_command_with_session(args).await;
        Some(Ok(JsonValue::Null))
    }
}

/// The live host, so a prompt builder can splice the `mcp_servers` section without owning it.
///
/// The original renders the section from the extension's own state while it builds the prompt. Here
/// the prompt builder and the extension are built at different times (the builder before the session,
/// the extension after it), and the section must still reflect the servers that connected a moment
/// later, so the host publishes a weak handle the builder reads on each render. A weak handle, because
/// the session owns the extension and a strong one would keep the session alive from inside its own
/// prompt.
static PROMPT_SOURCE: Mutex<Weak<McpExtensionHost>> = Mutex::new(Weak::new());

/// Publishes `host` as the section's source.
pub fn set_prompt_source(host: &Arc<McpExtensionHost>) {
    let mut source = PROMPT_SOURCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *source = Arc::downgrade(host);
}

/// The `mcp_servers` section for the live host, `renderServersSection(servers)`.
///
/// `None` when no session has published a host, when the host has no server to name (so the section
/// is absent from the prompt, as the original's is), and when the rendering came out empty.
#[must_use]
pub fn prompt_servers_section() -> Option<String> {
    let source = PROMPT_SOURCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let section = source.upgrade()?.servers_section()?;
    (!section.trim().is_empty()).then_some(section)
}

/// The live host, when a session published one.
fn live_host() -> Option<Arc<McpExtensionHost>> {
    PROMPT_SOURCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .upgrade()
}

/// One menu of the live host's manager, `ui.menu(build)`'s build half.
#[must_use]
pub fn manager_menu(view: &McpManagerView) -> Option<McpManagerMenu> {
    Some(live_host()?.manager_menu(view))
}

/// Runs a manager action against the live host, `runAction`.
pub async fn run_manager_action(server: &str, action: &str) {
    let Some(host) = live_host() else {
        return;
    };
    host.manager_action(server, action).await;
}

/// The menu a sub-view falls back to when its server left the configuration, `serverMenu`'s guard.
fn missing_server_menu(name: &str) -> McpManagerMenu {
    McpManagerMenu {
        title: name.to_owned(),
        empty: Some("This server is no longer configured.".to_owned()),
        confirm_label: String::new(),
        cancel_label: "back".to_owned(),
        ..McpManagerMenu::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, text: &str) -> McpServerEntry {
        let config = crate::mcp_servers::validate_mcp_server_config(
            name,
            &JsonValue::parse(text).expect("JSON"),
        )
        .expect("a valid entry");
        McpServerEntry {
            name: name.to_owned(),
            config,
            source: "/agent/mcp.json".to_owned(),
            scope: Some(McpConfigScope::Global),
            overridden_by: None,
        }
    }

    #[test]
    fn direct_tools_wait_and_indirect_tools_are_listed() {
        let direct = entry("docs", r#"{"command":"x","exposure":"direct"}"#);
        assert!(has_direct_tools(&direct));
        assert!(!has_indirect_tools(&direct));
        let overridden = entry(
            "docs",
            r#"{"command":"x","exposure":"direct","toolExposure":{"search":"codemode"}}"#,
        );
        assert!(has_direct_tools(&overridden));
        assert!(has_indirect_tools(&overridden));
        let hidden = entry("docs", r#"{"command":"x","exposure":"hidden"}"#);
        assert!(!has_direct_tools(&hidden));
        assert!(!has_indirect_tools(&hidden));
    }

    #[test]
    fn the_section_lists_only_indirect_servers_sorted() {
        let beta = entry("beta", r#"{"command":"x","exposure":"deferred"}"#);
        let alpha = entry("alpha", r#"{"command":"x","exposure":"codemode"}"#);
        let direct = entry("direct", r#"{"command":"x","exposure":"direct"}"#);
        let listings = [
            McpServerListing {
                entry: &beta,
                instructions: None,
            },
            McpServerListing {
                entry: &direct,
                instructions: None,
            },
            McpServerListing {
                entry: &alpha,
                instructions: None,
            },
        ];
        assert_eq!(
            render_servers_section(&listings).as_deref(),
            Some(
                "MCP servers whose tools are not declared to you. Call the tools of `codemode` \
                 servers from codemode scripts. Load the tools of `tool_search` servers with \
                 `tool_search`.\n- mcp__alpha (codemode)\n- mcp__beta (tool_search)"
            )
        );
    }

    #[test]
    fn a_disabled_server_is_not_listed() {
        let disabled = entry("docs", r#"{"command":"x","enabled":false}"#);
        assert_eq!(
            render_servers_section(&[McpServerListing {
                entry: &disabled,
                instructions: None,
            }]),
            None
        );
    }

    #[test]
    fn colliding_sanitized_names_get_the_hash_suffix() {
        // Two tools whose names sanitize to one MCP name: both get the suffix, as Codex does.
        let state_owners: HashMap<String, String> = HashMap::new();
        let plain: Vec<String> = ["a-b", "a_b"]
            .iter()
            .map(|tool| create_mcp_tool_name("s", tool, |_| false))
            .collect();
        let assign = |tool: &str,
                      owner: &str,
                      current: &mut HashSet<String>,
                      owners: &mut HashMap<String, String>| {
            let name = create_mcp_tool_name("s", tool, |candidate| {
                owners
                    .get(candidate)
                    .is_some_and(|existing| existing != owner)
                    || current.contains(candidate)
                    || plain.iter().filter(|entry| *entry == candidate).count() > 1
            });
            owners.insert(name.clone(), owner.to_owned());
            current.insert(name.clone());
            name
        };
        let mut owners = state_owners;
        let mut current = HashSet::new();
        let first = assign("a-b", "s\0a-b", &mut current, &mut owners);
        let second = assign("a_b", "s\0a_b", &mut current, &mut owners);
        assert!(first.starts_with("mcp__s__a_b_"), "{first}");
        assert!(second.starts_with("mcp__s__a_b_"), "{second}");
        assert_ne!(first, second);
    }

    #[test]
    fn the_status_text_names_each_server_and_its_exposure() {
        let host = McpExtensionHost::new(McpExtensionOptions {
            load_config: Some(Arc::new(|_| LoadedMcpConfig {
                servers: vec![
                    entry("docs", r#"{"command":"npx","args":["server"]}"#),
                    entry("off", r#"{"command":"x","enabled":false}"#),
                ],
                ..LoadedMcpConfig::default()
            })),
            ..McpExtensionOptions::default()
        });
        // No session: `session_start` needs one, so seed the state directly for the formatting test.
        {
            let mut state = host.lock();
            state.slots.push(Arc::new(ServerSlot::new(
                entry("docs", r#"{"command":"npx","args":["server"]}"#),
                None,
            )));
            state.slots.push(Arc::new(ServerSlot::new(
                entry("off", r#"{"command":"x","enabled":false}"#),
                None,
            )));
        }
        let text = host.status_text();
        assert!(text.contains("docs: starting (codemode)"), "{text}");
        assert!(text.contains("off: disabled (codemode)"), "{text}");
    }

    #[test]
    fn the_empty_status_text_names_the_config_files() {
        let host = McpExtensionHost::new(McpExtensionOptions::default());
        host.lock().agent_dir = PathBuf::from("/agent");
        assert_eq!(
            host.status_text(),
            "No MCP servers configured. Add them to /agent/mcp.json or .dpi/mcp.json."
        );
    }

    #[test]
    fn completions_offer_actions_then_servers() {
        let servers = vec![
            ("docs".to_owned(), "connected".to_owned()),
            ("search".to_owned(), "failed".to_owned()),
        ];
        assert_eq!(
            mcp_argument_completions("lo", &servers),
            vec![
                ("login ".to_owned(), "login".to_owned()),
                ("logout ".to_owned(), "logout".to_owned()),
            ]
        );
        assert_eq!(
            mcp_argument_completions("login d", &servers),
            vec![("login docs".to_owned(), "docs  connected".to_owned())]
        );
        assert!(mcp_argument_completions("login docs extra", &servers).is_empty());
        assert!(mcp_argument_completions("nope d", &servers).is_empty());
    }

    #[test]
    fn a_patch_keeps_the_transport_and_updates_the_field() {
        let base = entry("docs", r#"{"command":"x"}"#).config;
        let patched = apply_patch(
            &base,
            &McpServerConfigPatch {
                enabled: Some(false),
                exposure: Some(McpExposure::Deferred),
            },
        );
        assert_eq!(patched.exposure(), McpExposure::Deferred);
        assert_eq!(
            patched.as_object().get("enabled"),
            Some(&JsonValue::Bool(false))
        );
        assert_eq!(patched.kind(), "stdio");
    }

    #[test]
    fn attention_orders_sign_in_before_failure_before_connected() {
        assert!(
            attention_rank(Some(ServerState::NeedsAuth), true)
                < attention_rank(Some(ServerState::Failed), true)
        );
        assert!(
            attention_rank(Some(ServerState::Failed), true)
                < attention_rank(Some(ServerState::Disconnected), true)
        );
        assert!(attention_rank(Some(ServerState::Disconnected), true) < attention_rank(None, true));
        assert!(attention_rank(Some(ServerState::Connected), true) < attention_rank(None, false));
    }

    #[test]
    fn the_transport_description_is_the_url_or_the_command_line() {
        assert_eq!(
            describe_transport(&entry("docs", r#"{"url":"https://example.com/mcp"}"#)),
            "https://example.com/mcp"
        );
        assert_eq!(
            describe_transport(&entry("files", r#"{"command":"npx","args":["-y","srv"]}"#)),
            "npx -y srv"
        );
    }

    #[test]
    fn the_prompt_section_is_absent_until_a_server_is_configured() {
        // No host published: no section.
        let empty = McpExtensionHost::new(McpExtensionOptions::default());
        set_prompt_source(&empty);
        let host = empty;
        assert!(host.servers_section().is_none());
        assert_eq!(prompt_servers_section(), None, "no servers, no section");

        // A configured, enabled server with indirect tools: the section names it.
        host.lock().slots.push(Arc::new(ServerSlot::new(
            entry("docs", r#"{"command":"npx","args":["server"]}"#),
            None,
        )));
        let section = prompt_servers_section().expect("the section once a server is configured");
        // The section's own text: the prompt builder wraps it in `<mcp_servers>` when it renders.
        assert!(section.contains("- mcp__docs (codemode)"), "{section}");
        assert!(
            !section.contains('<'),
            "the section is not the wrapped tag: {section}"
        );

        // A disabled server is not listed, so the section is absent again.
        host.lock().slots.clear();
        host.lock().slots.push(Arc::new(ServerSlot::new(
            entry("docs", r#"{"command":"npx","enabled":false}"#),
            None,
        )));
        assert_eq!(prompt_servers_section(), None);
    }

    #[tokio::test]
    async fn the_extension_answers_mcp_and_refuses_other_commands() {
        let host = McpExtensionHost::new(McpExtensionOptions::default());
        let mut extension = McpExtension::new(host);
        assert_eq!(extension.name(), "mcp");
        assert_eq!(extension.path(), "builtin:mcp");
        // No session: `/mcp` reports nothing and returns silently rather than panicking, which is the
        // state a host that adds the extension before `session_start` is in.
        assert!(matches!(
            extension.call_command("mcp", "").await,
            Some(Ok(JsonValue::Null))
        ));
        assert!(extension.call_command("llama", "").await.is_none());
    }
}
