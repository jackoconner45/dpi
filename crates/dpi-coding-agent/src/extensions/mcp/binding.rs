// The live session, as the MCP extension reaches it.
//
// `McpExtensionHost` was ported against a `McpSession` seam - the members of `pi` the original's
// extension calls - but nothing implemented that seam, so the extension was a state machine with no
// host: configured servers were parsed, their tools never reached the model.
//
// This is the adapter. It is deliberately thin: every member forwards to a session method, and the
// one that matters - `register_tool` - goes through `SessionCore::register_live_tool`, which adds the
// definition in place and activates it under the registry's own `defaultActive` rule. Nothing here
// caches: the extension asks the session each time, which is how the original's `pi.getAllTools()`
// reads the live registry.

use std::path::PathBuf;
use std::sync::Arc;

use crate::core::agent_session::agent_session::SessionCore;
use crate::core::agent_session::tools::{
    ToolDefinition as SessionToolDefinition, ToolExposure as SessionToolExposure, ToolInfo,
};
use crate::core::extensions::runtime_binding::ExtensionRuntimeBinding;
use crate::extensions::mcp::index::{
    McpExtension, McpExtensionHost, McpExtensionOptions, McpSession, McpStartContext, NotifyLevel,
    set_prompt_source,
};
use crate::mcp_servers::RegisteredMcpServer;

/// The session behind an MCP extension.
pub struct SessionMcp {
    core: Arc<SessionCore>,
}

impl SessionMcp {
    /// An adapter over a live session.
    #[must_use]
    pub fn new(core: Arc<SessionCore>) -> Arc<Self> {
        Arc::new(Self { core })
    }
}

impl McpSession for SessionMcp {
    fn register_tool(&self, tool: SessionToolDefinition) {
        self.core.register_live_tool(tool);
    }

    fn all_tools(&self) -> Vec<ToolInfo> {
        // The session's own listing, so a tool an MCP server added is indistinguishable from any
        // other registration - which is what the extension's collision and namespace logic expects.
        self.core.all_tools()
    }

    fn get_active_tools(&self) -> Vec<String> {
        self.core.active_tool_names()
    }

    fn set_active_tools(&self, names: &[String]) {
        self.core.set_active_tools_by_name(names);
    }

    fn get_mcp_servers(&self) -> Vec<RegisteredMcpServer> {
        // `dpi.getMcpServers()`: the servers the extensions of this runtime registered, from the same
        // registry `dpi.registerMcpServer` writes into. Reading it through the session's runtime is
        // what makes an extension-contributed server connect next to the configured ones - it was an
        // empty list before, so a server an extension registered never had a connection.
        self.core.deps.extensions.mcp_servers()
    }

    fn notify(&self, message: &str, level: NotifyLevel) {
        // The extension's diagnostics - a server that failed to connect, a config error, a tool that
        // collided, the result of `login`/`logout`/`reconnect` - arrive here. The original raises them
        // through the extension API, so an interactive run draws them as status lines; it writes them
        // to stderr only where there is no UI. Both halves matter: dropping `info` is what made a
        // successful `login` report nothing at all, and writing any level straight to stderr is what
        // printed over the alternate screen.
        let tag = match level {
            NotifyLevel::Info => "info",
            NotifyLevel::Warning => "warning",
            NotifyLevel::Error => "error",
        };
        if !self.core.deps.extensions.notify_extension(message, tag) {
            eprintln!("mcp {tag}: {message}");
        }
    }
}

/// Starts the MCP extension for a session.
///
/// Builds the host over the session's working directory and the agent directory, then hands it the
/// session: `session_start` is where the original connects every configured server and registers its
/// tools. Called once, right after the session exists.
pub async fn start_mcp(
    core: Arc<SessionCore>,
    cwd: &str,
    agent_dir: &str,
    project_trusted: bool,
) -> Arc<McpExtensionHost> {
    let host = McpExtensionHost::new(McpExtensionOptions::default());
    host.session_start(
        &McpStartContext {
            cwd: PathBuf::from(cwd),
            agent_dir: PathBuf::from(agent_dir),
            project_trusted,
        },
        SessionMcp::new(core) as Arc<dyn McpSession>,
    );
    // `session_start` connects asynchronously, and the original's first prompt waits for the servers
    // whose tools are declared *directly* - otherwise the model's first request would go out before
    // those tools existed. A session with no configured server answers immediately.
    host.wait_for_direct_servers().await;
    // The prompt builder is built before this, so the section is published rather than handed over.
    set_prompt_source(&host);
    host
}

/// Adds the MCP extension to a host's runner and registers `/mcp`.
///
/// What `pi.on(...)`'s subscriptions and `pi.registerCommand("mcp", ...)` do in the original: from
/// here the runner dispatches `session_start`'s host through `session_shutdown`, `turn_start` and
/// `tool_call`, and resolves `/mcp` to [`McpExtension::call_command`]. Called once, right after
/// [`start_mcp`], because the extension acts on the session that already exists.
pub async fn attach_mcp_extension(
    binding: &Arc<ExtensionRuntimeBinding>,
    host: Arc<McpExtensionHost>,
) {
    let extension = McpExtension::new(Arc::clone(&host));
    binding
        .with_runner_locked_async(move |runner| {
            runner.bridge().register_command(
                "builtin:mcp".to_owned(),
                "mcp".to_owned(),
                "Manage MCP servers".to_owned(),
            );
            runner.add(Box::new(extension));
        })
        .await;
    // `session_start` ran before this extension joined the runner, so a server registered during that
    // dispatch - or any earlier one - has no slot yet. `mcp_servers_change` is the handler that
    // connects whatever the registry holds, so it is dispatched once here; the host skips servers it
    // already has, which makes the call idempotent next to `session_start`.
    host.mcp_servers_change().await;
}

/// The exposure a session tool reports, as the MCP extension's own enum.
#[must_use]
pub fn session_exposure(exposure: SessionToolExposure) -> SessionToolExposure {
    exposure
}
