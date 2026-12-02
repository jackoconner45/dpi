// The live `ExtensionRuntime`: the session-facing seam bound to the real runner.
//
// `ExtensionRunner` owns its extension list behind `&mut self`; `ExtensionRuntime` answers from `&self`.
// A tokio mutex is the bridge for dispatching: an event locks it for the whole dispatch. The three
// questions that only *read* registrations - tools, commands, flag values - do not take it at all:
// they read the bridge's registration table, which is the same table dpi's `getAllRegisteredTools()`
// walks, and which only grows. That is what lets them answer while a dispatch is in flight.
//
// A registered tool's `execute` and a command's handler reach the owning extension's thread through a
// shared handle to the runner, because the body is JavaScript the extension owns and the host only
// knows its name.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_agent::{AgentMessage, AgentToolResult, ToolFailure};
use dpi_ai_core::{JsNumber, JsonObject, JsonValue};

use crate::core::agent_session::config::{PromptOptionsState, RunTrigger};
use crate::core::agent_session::extensions::{
    BeforeAgentStartResult, BeforeCompactResult, BeforeTreeResult, BoundaryPreviewFn,
    BoundaryResult, CommandFuture, CommandHandler, ExtensionRuntime, InputDecision,
    RegisteredCommand, ResourcePaths,
};
use crate::core::agent_session::seams::{CompactionPreparation, SessionEntry};
use crate::core::agent_session::tools::{ToolDefinition, ToolSource};
use crate::core::agent_session_services::ExtensionLoadError;
use crate::core::extensions::runner::{BeforeAgentStartTrigger, ExtensionRunner};
use crate::core::extensions::session_access::SessionAccess;
use crate::core::source_info::{
    SourceInfo, SourceOrigin, SourceScope, create_synthetic_source_info, get_synthetic_path_source,
};
use crate::core::system_prompt::BuildSystemPromptOptions;
use crate::core::tools::tool_definition_wrapper::{ExecutableTool, ToolExecuteFn, ToolInvocation};
use crate::extensions::js::api::{HostBridge, ToolSpec};
use crate::extensions::js::registry::{
    DiscoveredExtension, discover, discover_in_dir, resolve_extension_entries,
};
use crate::extensions::js::type_erasure::erase_extension_source;
use crate::extensions::{
    DiscoverReason, ExtensionError, ExtensionEvent, ExtensionHost, ExtensionMode, ExtensionReply,
    InputSource, ToolResultEdit, ToolResultFields,
};

/// A runtime backed by one `ExtensionRunner`, with the mode and load failures it was bound with.
pub struct ExtensionRuntimeBinding {
    /// The runner, shared because a registered tool's and command's execute closure outlives the
    /// question that built it: the closure reaches the owning extension's thread through this handle.
    runner: Arc<tokio::sync::Mutex<ExtensionRunner>>,
    /// The registration table every scripted extension of this runner reports to.
    ///
    /// Kept beside the runner rather than read through it: `registered_tools`, `commands` and
    /// `flag_values` answer from `&self`, and the runner is only reachable through its lock, which a
    /// dispatch holds. The table itself only grows, so reading it without the runner is the same
    /// answer dpi's `getAllRegisteredTools()` gives.
    bridge: Mutex<Arc<HostBridge>>,
    cwd: String,
    /// The agent directory, which decides whether an extension's path is user- or project-scoped.
    ///
    /// The original reads provenance from the package manager's metadata registry, which this
    /// binding is never handed - it is given paths, not records. What it can do is recognise the
    /// layouts that registry describes (a package's `npm/node_modules/<pkg>` and `git/<host>/<path>`
    /// install directories, and the two `extensions` directories), which
    /// [`crate::core::source_info::installed_package_source_info`] and
    /// [`source_info_for_real_path`] do.
    agent_dir: String,
    /// The provenance of each extension this binding loaded, by the path its registrations report as
    /// their owner.
    ///
    /// Kept beside the runner for the reason the registration table is: `commands()` answers from
    /// `&self`. The entries are computed once, when the extension is loaded, rather than per
    /// question, and [`Self::attach_source_infos`] lets a host that does hold the loader's records
    /// replace them.
    source_infos: Mutex<BTreeMap<String, SourceInfo>>,
    mode: ExtensionMode,
    load_errors: Vec<ExtensionLoadError>,
    /// The `--flag` values the host applied, so a reload can replay them.
    ///
    /// dpi's `runtime.flagValues` outlives a runner rebuild the same way: it is the map
    /// `_buildRuntime({ flagValues })` seeds the next runner with.
    flag_values: Mutex<BTreeMap<String, JsonValue>>,
    /// The MCP servers these extensions registered, `runtime.mcpServers`.
    ///
    /// One registry per runtime, shared with the scripted extensions' bridge and with the MCP
    /// extension through [`crate::core::agent_session::extensions::ExtensionRuntime`]: the bridge is
    /// where `dpi.registerMcpServer` writes, and the MCP extension reads the list at `session_start`
    /// to connect them.
    mcp_servers: Arc<crate::mcp_servers::McpServerRegistry>,
    /// Servers already reported as unconnected, `reportedMcpServers`, so a repeated check is quiet.
    reported_mcp_servers: Mutex<std::collections::BTreeSet<String>>,
    /// Where a handler failure goes. A UI host installs one that draws the failure as a transcript
    /// line, the way the original's `showExtensionError` appends a red row; with none installed the
    /// failure is logged (interactive) or printed (headless).
    error_sink: Mutex<Option<ExtensionErrorSink>>,
}

/// The closure a UI host installs to show a handler failure, `onError`'s listener.
pub type ExtensionErrorSink = Arc<dyn Fn(&ExtensionError) + Send + Sync>;

impl ExtensionRuntimeBinding {
    /// A runtime with no extensions, answering for `cwd` in `mode`.
    #[must_use]
    pub fn empty(cwd: impl Into<String>, mode: ExtensionMode) -> Self {
        let cwd = cwd.into();
        let bridge = HostBridge::new(cwd.clone(), mode.as_str());
        let mcp_servers = Arc::new(crate::mcp_servers::McpServerRegistry::new());
        bridge.bind_mcp_servers(Arc::clone(&mcp_servers));
        let binding = Self {
            runner: Arc::new(tokio::sync::Mutex::new(ExtensionRunner::new(cwd.clone()))),
            bridge: Mutex::new(bridge),
            cwd,
            agent_dir: default_agent_dir(),
            source_infos: Mutex::new(BTreeMap::new()),
            mode,
            load_errors: Vec::new(),
            flag_values: Mutex::new(BTreeMap::new()),
            mcp_servers,
            reported_mcp_servers: Mutex::new(std::collections::BTreeSet::new()),
            error_sink: Mutex::new(None),
        };
        binding.watch_mcp_servers();
        binding
    }

    /// Discovers and loads the user's extensions from the two standard directories, `<cwd>/.dpi/extensions`
    /// and `<agent_dir>/extensions`, through the existing QuickJS registry.
    #[must_use]
    pub fn discover(cwd: &Path, agent_dir: &Path, mode: ExtensionMode) -> Self {
        Self::load_discovered(cwd, agent_dir, mode, true)
    }

    /// Loads global extensions without executing extensions from an untrusted project.
    #[must_use]
    pub fn discover_untrusted(cwd: &Path, agent_dir: &Path, mode: ExtensionMode) -> Self {
        Self::load_discovered(cwd, agent_dir, mode, false)
    }

    fn load_discovered(cwd: &Path, agent_dir: &Path, mode: ExtensionMode, trusted: bool) -> Self {
        let project_extensions = cwd
            .join(crate::config::DEFAULT_CONFIG_DIR_NAME)
            .join("extensions");
        let found = discover(cwd, agent_dir, &[])
            .into_iter()
            .filter(|extension| trusted || !extension.path.starts_with(&project_extensions))
            .collect();
        Self::load_paths(cwd, agent_dir, mode, found, Vec::new())
    }

    /// Loads previously resolved extension paths in their given order.
    #[must_use]
    pub fn from_paths(cwd: &Path, mode: ExtensionMode, paths: &[String]) -> Self {
        let agent_dir = std::path::PathBuf::from(default_agent_dir());
        Self::from_paths_in(cwd, &agent_dir, mode, paths)
    }

    /// Loads previously resolved extension paths, knowing the agent directory they may live under.
    ///
    /// The agent directory decides the provenance a command and a tool report (`user` for an
    /// extension under `<agent_dir>/extensions`, `project` under `<cwd>/.dpi/extensions`), which is
    /// what the original reads from its package metadata.
    #[must_use]
    pub fn from_paths_in(
        cwd: &Path,
        agent_dir: &Path,
        mode: ExtensionMode,
        paths: &[String],
    ) -> Self {
        let mut found = Vec::new();
        let mut errors = Vec::new();
        for path in paths {
            if path.starts_with("builtin:") {
                errors.push(ExtensionLoadError {
                    path: path.clone(),
                    error: format!("Unknown built-in extension: {path}"),
                });
                continue;
            }
            let path = Path::new(path);
            if path.is_dir() {
                let entries = resolve_extension_entries(path);
                if entries.is_empty() {
                    let entries = discover_in_dir(path);
                    if entries.is_empty() {
                        errors.push(ExtensionLoadError {
                            path: path.to_string_lossy().into_owned(),
                            error: "No extension entry point found".to_owned(),
                        });
                    }
                    found.extend(entries);
                } else {
                    found.extend(entries.into_iter().map(|path| DiscoveredExtension {
                        name: extension_path_name(&path),
                        path,
                    }));
                }
            } else {
                found.push(DiscoveredExtension {
                    name: extension_path_name(path),
                    path: path.to_owned(),
                });
            }
        }
        Self::load_paths(cwd, agent_dir, mode, found, errors)
    }

    fn load_paths(
        cwd: &Path,
        agent_dir: &Path,
        mode: ExtensionMode,
        found: Vec<DiscoveredExtension>,
        mut load_errors: Vec<ExtensionLoadError>,
    ) -> Self {
        let cwd_text = cwd.to_string_lossy().into_owned();
        let agent_dir_text = agent_dir.to_string_lossy().into_owned();
        let mut runner = ExtensionRunner::new(cwd_text.clone());
        // The registry every `dpi.registerMcpServer` of this runtime writes into, bound before the
        // first extension loads: a registration made inside a factory must be there when the MCP
        // extension reads the list at `session_start`.
        let mcp_servers = Arc::new(crate::mcp_servers::McpServerRegistry::new());
        runner.bridge().bind_mcp_servers(Arc::clone(&mcp_servers));
        let mut seen = std::collections::HashSet::new();
        let mut source_infos: BTreeMap<String, SourceInfo> = BTreeMap::new();
        for found in found {
            let key = std::fs::canonicalize(&found.path).unwrap_or_else(|_| found.path.clone());
            if !seen.insert(key) {
                continue;
            }
            let path = found.path.to_string_lossy().into_owned();
            // The provenance this extension's commands and tools report, computed once from the path
            // it was loaded from: a package's install directory names its package, and the two
            // `extensions` directories name their scope. The resource loader's metadata registry is
            // the authority where a host has it; `attach_source_infos` is how such a host replaces
            // these.
            source_infos.insert(
                path.clone(),
                source_info_for_extension_path(&path, &agent_dir_text, &cwd_text),
            );
            let source = match std::fs::read_to_string(&found.path) {
                Ok(source) => source,
                Err(error) => {
                    load_errors.push(ExtensionLoadError {
                        path,
                        error: error.to_string(),
                    });
                    continue;
                }
            };
            // The runner is the CLI's extension path, so the erase has to happen here too; the other
            // paths are `FileModuleLoader` (tests and the resource loader) and `modules::resolve`
            // (a `.ts` file another extension imports).
            let source = match erase_extension_source(&found.path, &source) {
                Ok(source) => source,
                Err(error) => {
                    load_errors.push(ExtensionLoadError { path, error });
                    continue;
                }
            };
            if let Err(error) = runner.add_scripted(found.name, path.clone(), &source) {
                load_errors.push(ExtensionLoadError {
                    path,
                    error: error.to_string(),
                });
            }
        }
        // `detectExtensionConflicts`: a tool or flag name two extensions both registered. Every
        // extension stays loaded - the first owner keeps the name - and the conflict is a load error
        // for the later extension, which is how the original reports it.
        for (path, error) in runner.registration_conflicts() {
            load_errors.push(ExtensionLoadError { path, error });
        }
        // The `dpi.registerMcpServer` calls the factories made: applied now, so the registry holds them
        // when the MCP extension reads it at `session_start`. A refusal is the load error the
        // original's throw inside the factory produces.
        for (path, error) in runner.bridge().apply_mcp_server_requests() {
            load_errors.push(ExtensionLoadError { path, error });
        }
        let bridge = Arc::clone(runner.bridge());
        let binding = Self {
            runner: Arc::new(tokio::sync::Mutex::new(runner)),
            bridge: Mutex::new(bridge),
            cwd: cwd_text,
            agent_dir: agent_dir_text,
            source_infos: Mutex::new(source_infos),
            mode,
            load_errors,
            flag_values: Mutex::new(BTreeMap::new()),
            mcp_servers,
            reported_mcp_servers: Mutex::new(std::collections::BTreeSet::new()),
            error_sink: Mutex::new(None),
        };
        binding.watch_mcp_servers();
        binding
    }

    /// Makes a later `dpi.registerMcpServer` reach the MCP extension, `setChangeListener`.
    ///
    /// The original's runner installs this when it binds and emits `mcp_servers_change` on every
    /// change, which is how a server registered *after* `session_start` still connects. Its `void
    /// this.emit(...)` does not await the dispatch, and neither does this: the registration runs on
    /// the extension's own thread while a handler may hold the runner's lock, so the emit has to be
    /// its own task. With no runtime in scope there is no dispatch loop to emit into, so the listener
    /// is a no-op rather than a panic.
    fn watch_mcp_servers(&self) {
        let runner = Arc::downgrade(&self.runner);
        let servers = Arc::clone(&self.mcp_servers);
        self.mcp_servers.set_change_listener(Some(Arc::new(move || {
            use crate::extensions::ExtensionEvent;
            let (Some(runner), Ok(handle)) =
                (runner.upgrade(), tokio::runtime::Handle::try_current())
            else {
                return;
            };
            let listing = crate::mcp_servers::registered_mcp_servers_json(&servers.list());
            let listing = dpi_ai_core::JsonValue::parse(&listing)
                .ok()
                .and_then(|parsed| parsed.as_array().map(<[_]>::to_vec))
                .unwrap_or_default();
            handle.spawn(async move {
                let mut runner = runner.lock().await;
                runner
                    .emit(&ExtensionEvent::McpServersChange { servers: listing })
                    .await;
            });
        })));
    }

    /// The registration table the loaded extensions report to.
    fn host_bridge(&self) -> Arc<HostBridge> {
        Arc::clone(
            &self
                .bridge
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// The flags the loaded extensions registered, in registration order.
    ///
    /// Read from the bridge rather than from the resource loader's metadata: an extension installed
    /// from a package (`<agent_dir>/npm/node_modules/...`) is evaluated by this binding, not by the
    /// loader, so the loader's list has no flags for it - which is why `--help` showed no
    /// `Extension CLI Flags` block at all. This is also the table `apply_flag_values` validates
    /// against, so the help page cannot describe a flag the command line would refuse.
    #[must_use]
    pub fn registered_flags(&self) -> Vec<crate::extensions::js::api::FlagSpec> {
        self.host_bridge().flags()
    }

    /// The interface state the extensions set through `ctx.ui`, in key order.
    ///
    /// The interactive renderer polls this once per frame: a widget or a status line is set from the
    /// extension's own thread while the TUI loop runs, so there is no event to listen for.
    #[must_use]
    pub fn ui_state(&self) -> std::collections::BTreeMap<String, String> {
        self.host_bridge().ui_state()
    }

    /// Installs the answerer for `ctx.ui` dialogs, which the interactive host binds to its loop.
    ///
    /// The sink runs on the extension's thread and blocks until the user answers, so the host parks
    /// the request and answers it from the UI loop.
    pub fn bind_dialog_sink(&self, sink: Box<dyn Fn(&str, &str) -> String + Send + Sync>) {
        self.host_bridge().bind_dialog_sink(sink);
    }

    /// Extensions that were found but could not be read or compiled.
    #[must_use]
    pub fn load_errors(&self) -> &[ExtensionLoadError] {
        &self.load_errors
    }

    /// What the extensions reported through `ctx.ui.notify`, in call order.
    ///
    /// dpi hands a headless run a no-op UI context; recording the notifications is what lets a host with
    /// a UI drain them, and what lets a test observe what a command or a handler told the user.
    #[must_use]
    pub fn notifications(&self) -> Vec<crate::extensions::js::api::Notification> {
        self.host_bridge().notifications()
    }

    /// Reports a diagnostic the way `ctx.ui.notify` would, and says whether a UI drew it.
    ///
    /// Rust-side extension hosts (the MCP session is one) have diagnostics of their own that belong on
    /// the same channel: the original raises them through the extension API, so an interactive run
    /// shows them as status lines. `false` means no sink is installed - a print run or a test - and the
    /// caller has to write the line itself.
    pub fn notify_extension(&self, message: &str, level: &str) -> bool {
        self.host_bridge()
            .notify_with_sink(message.to_owned(), level.to_owned())
    }

    /// Binds the live session an extension reads and writes through `ctx.sessionManager`.
    ///
    /// The binding is built before the session exists - the hosts need the extensions' flags and
    /// tools to build it - so this is called once afterwards, with the session the host just created.
    /// A second call replaces the handle, which is what a `/new` session swap wants, and a binding
    /// that is never bound answers an empty transcript rather than failing.
    pub fn bind_session(&self, access: Arc<dyn SessionAccess>) {
        self.host_bridge().bind_session(access);
    }

    /// Binds the model runtime an extension reaches through `ctx.modelRegistry`.
    ///
    /// Called by the same host call as [`Self::bind_session`]: both capabilities exist once the host
    /// has built its runtime and transport, and both are absent for a binding that a test drives.
    pub fn bind_models(&self, access: Arc<dyn crate::core::extensions::model_access::ModelAccess>) {
        self.host_bridge().bind_models(access);
    }

    /// Installs the sink a UI host draws `ctx.ui.notify` with.
    ///
    /// A UI host calls this with a closure that writes one line; the bridge then draws each
    /// notification as the handler raises it, which is where the original's `notify` writes.
    pub fn set_notification_sink(&self, sink: Arc<dyn Fn(&str, &str) + Send + Sync>) {
        self.host_bridge().set_notification_sink(sink);
    }

    /// Installs the sink a UI host shows a handler failure with, `onError`.
    ///
    /// The original's interactive mode appends `Extension "<path>" error: <message>` to the chat; the
    /// closure a host passes here is the same place for it. Without one, a failure is logged rather
    /// than printed while the TUI owns the screen.
    pub fn set_error_sink(&self, sink: ExtensionErrorSink) {
        *self
            .error_sink
            .lock()
            .expect("the error sink mutex is never poisoned") = Some(sink);
    }

    /// Reports the failures one dispatch left behind.
    fn report(&self, errors: Vec<ExtensionError>) {
        let sink = self
            .error_sink
            .lock()
            .expect("the error sink mutex is never poisoned")
            .clone();
        for error in errors {
            report_failure(self.mode, sink.clone(), &error);
        }
    }

    /// Applies `--flag` values from the command line, as `_buildRuntime({ flagValues })` does before
    /// the runner is built: an override wins over the declared default and `dpi.getFlag` reads it.
    ///
    /// Returns the diagnostics `applyExtensionFlagValues` produces - an unknown name, or a string flag
    /// without a value - so a host that applies them here reports the original's text. The values the
    /// rules accept are written where `dpi.getFlag` reads them.
    pub fn apply_flag_values(
        &self,
        values: Option<&BTreeMap<String, JsonValue>>,
    ) -> Vec<crate::core::agent_session_services::AgentSessionRuntimeDiagnostic> {
        let registered = self.registered_flag_types();
        crate::core::agent_session_services::resolve_extension_flag_values(
            &registered,
            values,
            |name, value| self.store_flag_value(name, value),
        )
    }

    /// The flags the loaded extensions registered, by name, in `applyExtensionFlagValues`'s shape.
    ///
    /// The first registration of a name wins, which is the original's rule for the map the command
    /// line's values are validated against.
    #[must_use]
    pub fn registered_flag_types(
        &self,
    ) -> BTreeMap<String, crate::core::agent_session_services::ExtensionFlagType> {
        use crate::core::agent_session_services::ExtensionFlagType;
        let mut registered: BTreeMap<String, ExtensionFlagType> = BTreeMap::new();
        for flag in self.host_bridge().flags() {
            registered.entry(flag.name).or_insert(match flag.kind {
                crate::extensions::js::api::FlagKind::Boolean => ExtensionFlagType::Boolean,
                crate::extensions::js::api::FlagKind::String => ExtensionFlagType::String,
            });
        }
        registered
    }

    /// Sets a flag value and writes it onto the bridge, which is where `dpi.getFlag` reads it.
    fn store_flag_value(&self, name: String, value: JsonValue) {
        self.flag_values
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.clone(), value.clone());
        self.host_bridge().set_flag(name, value.to_json_text());
    }

    /// Writes the stored overrides onto `bridge`, which is what the extensions read.
    fn push_flag_values(&self, bridge: &HostBridge) {
        let stored = self
            .flag_values
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (name, value) in stored.iter() {
            bridge.set_flag(name.clone(), value.to_json_text());
        }
    }

    /// The provenance of one extension's registrations, from the path it was loaded from.
    ///
    /// A command's `source_info` is this, and a tool's `ToolSource::Extension(<path>)` names the same
    /// record: both are the extension's, not a guess from the file's directory
    /// (`applyExtensionSourceInfo` assigns the extension's record to everything it registered).
    fn source_info_for(&self, path: &str) -> SourceInfo {
        if let Some(source) = get_synthetic_path_source(path) {
            let mut options = crate::core::source_info::SyntheticSourceInfoOptions::new(&source);
            options.base_dir = None;
            return create_synthetic_source_info(path, &options);
        }
        if let Some(known) = self
            .source_infos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(path)
        {
            return known.clone();
        }
        source_info_for_extension_path(path, &self.agent_dir, &self.cwd)
    }

    /// Records the provenance a host holds for each extension path, replacing the binding's own.
    ///
    /// The resource loader computes an extension's `SourceInfo` from the package manager's metadata
    /// registry (`apply_extension_source_info`), which is exact where a path alone is only a good
    /// reading of the layout: a repository installed at a pinned ref, for instance, is named by the
    /// configured spec rather than by the checkout directory. A host that has those records - the
    /// interactive mode's `AppResources::extension_records()` is one - hands them here after loading
    /// and before any command or tool is asked about.
    pub fn attach_source_infos(&self, infos: impl IntoIterator<Item = (String, SourceInfo)>) {
        let mut known = self
            .source_infos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (path, info) in infos {
            known.insert(path, info);
        }
    }

    /// The provenance one extension's registrations report, by the path that owns them.
    ///
    /// The same record `commands()` puts on a command, so a caller that sees a tool's
    /// `ToolSource::Extension(owner)` can ask for the package and scope behind it.
    #[must_use]
    pub fn source_info_for_owner(&self, owner: &str) -> SourceInfo {
        self.source_info_for(owner)
    }

    /// The providers extensions registered while loading, `bindCore`'s deferred queue.
    ///
    /// Taken once: the install step applies them to the runtime, and a second call answers nothing.
    #[must_use]
    pub fn take_provider_registrations(
        &self,
    ) -> Vec<crate::extensions::js::api::ProviderRegistration> {
        self.host_bridge().take_provider_registrations()
    }

    /// The virtual-model definitions extensions registered while loading.
    ///
    /// A definition carries its router as a function, which JSON cannot express, so this build can
    /// report them but not install them; `take_virtual_model_registrations`'s caller says so.
    #[must_use]
    pub fn take_virtual_model_registrations(&self) -> Vec<String> {
        self.host_bridge().take_virtual_model_registrations()
    }

    /// Replaces the runner with extensions loaded from the supplied paths.
    ///
    /// Async like the rest of the binding: the runner lock is a Tokio mutex, and `blocking_lock`
    /// panics on a thread that is already driving a runtime, which every caller is.
    pub(crate) async fn reload_paths(&self, paths: &[String]) -> Vec<ExtensionLoadError> {
        let replacement = Self::from_paths_in(
            Path::new(&self.cwd),
            Path::new(&self.agent_dir),
            self.mode,
            paths,
        );
        {
            let mut current = self.runner.lock().await;
            let mut incoming = replacement.runner.lock().await;
            // The previous runner goes into the replacement and is dropped with it, which is what
            // stops the extensions it loaded: a JavaScript extension joins its own thread on drop.
            std::mem::swap(&mut *current, &mut *incoming);
        }
        *self
            .bridge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = replacement.host_bridge();
        // The provenance is per loaded path, so it is replaced with the extension set: a path the
        // reload dropped must not keep answering its old package.
        *self
            .source_infos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = replacement
            .source_infos
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A reload is a fresh runner over a fresh bridge, so the overrides have to be replayed onto
        // it: dpi carries `getFlagValues()` from the old runner into `_buildRuntime`.
        let bridge = self.host_bridge();
        self.push_flag_values(&bridge);
        replacement.load_errors
    }
    /// Adds a compiled built-in extension and registers its command on the bridge.
    ///
    /// Scripted extensions register through `ExtensionApi` at load; a compiled built-in has no
    /// load step, so the host adds it directly: the extension joins the runner's dispatch and its
    /// command joins the bridge table the session's `command(name)` lookup reads. The bridge
    /// registration is what makes `/name` resolve; without it the extension would load silently
    /// and its command would answer "unknown command".
    /// Runs `f` against the runner behind the lock, for compiled built-ins that join it directly.
    ///
    /// `commands()` answers from the bridge beside the runner - the table scripted extensions
    /// report to - so the runner's own bridge copy is incidental here: it is registered too, so a
    /// caller that reads either copy sees the command. Tokio's `blocking_lock` is how the sibling
    /// seams below already take this lock from sync code.
    pub fn with_runner_locked(
        &self,
        f: impl FnOnce(&mut crate::core::extensions::runner::ExtensionRunner),
    ) {
        let mut runner = self.runner.blocking_lock();
        f(&mut runner);
        let commands = runner.bridge().commands();
        replay_commands(&self.host_bridge(), &commands);
    }

    /// The async half of `with_runner_locked`: the same registration replay under an awaited lock.
    ///
    /// `blocking_lock` panics on a thread driving an async task, so a caller already on the runtime
    /// awaits this instead; sync callers keep `with_runner_locked`, and the two share the replay.
    pub async fn with_runner_locked_async(
        &self,
        f: impl FnOnce(&mut crate::core::extensions::runner::ExtensionRunner),
    ) {
        let mut runner = self.runner.lock().await;
        f(&mut runner);
        let commands = runner.bridge().commands();
        drop(runner);
        replay_commands(&self.host_bridge(), &commands);
    }
}

/// Copies commands the runner's own bridge holds onto the binding's table, skipping the ones it
/// already answers.
///
/// The replay exists for a runner whose bridge is a *different* table (a replaced runner, or one
/// built by hand); when the runner shares the binding's [`HostBridge`] - which is what
/// [`ExtensionRuntimeBinding::load_paths`] builds - every registration is already there and copying
/// the table onto itself would register each command twice. The session's `command(name)` lookup
/// then saw `zzprobe:1`/`zzprobe:2` and nothing named `zzprobe`, so `/zzprobe` fell through to the
/// model as prompt text.
fn replay_commands(host: &Arc<HostBridge>, source: &[crate::extensions::js::api::CommandSpec]) {
    let mut known: Vec<(String, String)> = host
        .commands()
        .into_iter()
        .map(|spec| (spec.owner, spec.name))
        .collect();
    for spec in source {
        let key = (spec.owner.clone(), spec.name.clone());
        if known.contains(&key) {
            continue;
        }
        host.register_command(
            spec.owner.clone(),
            spec.name.clone(),
            spec.description.clone(),
        );
        known.push(key);
    }
}

fn extension_path_name(path: &Path) -> String {
    path.file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("extension")
        .to_owned()
}

/// The agent directory this build is configured with, which decides an extension's scope.
fn default_agent_dir() -> String {
    crate::config::get_agent_dir(&crate::config::PackageInfo::defaults())
}

/// The provenance of an extension the binding loaded, from its path alone.
///
/// A synthetic path names its source; an installed package names its package
/// ([`crate::core::source_info::installed_package_source_info`]); anything else is decided by the two
/// `extensions` directories ([`source_info_for_real_path`]).
fn source_info_for_extension_path(path: &str, agent_dir: &str, cwd: &str) -> SourceInfo {
    if let Some(source) = get_synthetic_path_source(path) {
        let mut options = crate::core::source_info::SyntheticSourceInfoOptions::new(&source);
        options.base_dir = None;
        return create_synthetic_source_info(path, &options);
    }
    if let Some(installed) =
        crate::core::source_info::installed_package_source_info(path, agent_dir, cwd)
    {
        return installed;
    }
    source_info_for_real_path(path, agent_dir, cwd)
}

/// The provenance of an extension loaded from a real path, as `addAutoDiscoveredResources` assigns
/// one: `auto` under the user's or the project's `extensions` directory, and `local`/`temporary`
/// for a path neither root claims.
///
/// The original reads this from the package manager's metadata registry, which the binding has no
/// handle to; comparing the two roots it does know against the path is the same answer for the two
/// directories extensions are discovered in.
fn source_info_for_real_path(path: &str, agent_dir: &str, cwd: &str) -> SourceInfo {
    let resolved = crate::utils::paths::resolve_path(
        path,
        cwd,
        &crate::utils::paths::PathInputOptions::default(),
    );
    for (root, scope) in [
        (agent_dir.to_owned(), SourceScope::User),
        (
            Path::new(cwd)
                .join(crate::config::DEFAULT_CONFIG_DIR_NAME)
                .to_string_lossy()
                .into_owned(),
            SourceScope::Project,
        ),
    ] {
        let extensions = Path::new(&root).join("extensions");
        if Path::new(&resolved).starts_with(&extensions) {
            return SourceInfo {
                path: path.to_owned(),
                source: "auto".to_owned(),
                scope,
                origin: SourceOrigin::TopLevel,
                base_dir: Some(root),
                changelog_path: None,
            };
        }
    }
    let base_dir = Path::new(&resolved)
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned());
    SourceInfo {
        path: path.to_owned(),
        source: "local".to_owned(),
        scope: SourceScope::Temporary,
        origin: SourceOrigin::TopLevel,
        base_dir,
        changelog_path: None,
    }
}

/// A command handler that reaches the extension that registered the command.
///
/// The runner is behind the shared lock because a handler is built from `&self` but the extension's
/// thread is reached through `&mut ExtensionRunner`.
fn command_handler(
    runner: Arc<tokio::sync::Mutex<ExtensionRunner>>,
    owner: String,
    name: String,
) -> CommandHandler {
    Arc::new(move |args: String, host: &dyn ExtensionHost| {
        let runner = Arc::clone(&runner);
        let owner = owner.clone();
        let name = name.clone();
        // The host is borrowed for the length of the call, which a boxed future cannot own, so its
        // answers are copied out first: they are what `ctx.cwd`, `ctx.mode` and `ctx.sessionManager`
        // report to the command's handler.
        let command_host = CommandHost::of(host);
        Box::pin(async move {
            let mut runner = runner.lock().await;
            runner
                .call_command(&owner, &name, &args, &command_host)
                .await
        }) as CommandFuture
    })
}

/// The host a command's handler sees, copied from the host that invoked it.
struct CommandHost {
    cwd: String,
    mode: ExtensionMode,
    idle: bool,
    project_trusted: bool,
    session_id: Option<String>,
    session_file: Option<String>,
    model: Option<(String, String)>,
}

impl CommandHost {
    fn of(host: &dyn ExtensionHost) -> Self {
        Self {
            cwd: host.cwd().to_owned(),
            mode: host.mode(),
            idle: host.is_idle(),
            project_trusted: host.is_project_trusted(),
            session_id: host.session_id().map(str::to_owned),
            session_file: host.session_file().map(str::to_owned),
            model: host
                .model()
                .map(|(provider, model)| (provider.to_owned(), model.to_owned())),
        }
    }
}

impl ExtensionHost for CommandHost {
    fn mode(&self) -> ExtensionMode {
        self.mode
    }

    fn cwd(&self) -> &str {
        &self.cwd
    }

    fn is_idle(&self) -> bool {
        self.idle
    }

    fn is_project_trusted(&self) -> bool {
        self.project_trusted
    }

    fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    fn session_file(&self) -> Option<&str> {
        self.session_file.as_deref()
    }

    fn model(&self) -> Option<(&str, &str)> {
        self.model
            .as_ref()
            .map(|(provider, model)| (provider.as_str(), model.as_str()))
    }
}

/// The session's definition for a tool an extension registered, whose `execute` calls the extension.
///
/// The parameters schema is the extension's own JSON Schema, carried through [`crate::typebox::Schema::Unsafe`]:
/// an extension declares an arbitrary schema and TypeBox's typed builders cannot hold one.
fn registered_tool_definition(
    spec: &ToolSpec,
    runner: Arc<tokio::sync::Mutex<ExtensionRunner>>,
) -> ToolDefinition {
    let schema = spec
        .parameters
        .clone()
        .map_or_else(|| JsonValue::Object(JsonObject::new()), JsonValue::from);
    let mut definition = crate::extensions::tool_definition::ToolDefinition::new(
        spec.name.clone(),
        spec.description.clone(),
        crate::typebox::Schema::Unsafe { schema },
    );
    if !spec.label.is_empty() {
        definition.label = spec.label.clone();
    }
    let snippet = spec.prompt_snippet.trim();
    definition.prompt_snippet = (!snippet.is_empty()).then(|| snippet.to_owned());
    definition.prompt_guidelines = spec
        .prompt_guidelines
        .iter()
        .map(|guideline| guideline.trim().to_owned())
        .filter(|guideline| !guideline.is_empty())
        .collect();

    let owner = spec.owner.clone();
    let name = spec.name.clone();
    let execute: ToolExecuteFn = Arc::new(move |invocation: ToolInvocation| {
        let runner = Arc::clone(&runner);
        let owner = owner.clone();
        let name = name.clone();
        Box::pin(async move {
            let mut runner = runner.lock().await;
            let value = runner
                .call_tool(&owner, &name, &invocation.arguments)
                .await
                .map_err(|error| ToolFailure::new(error.message))?;
            agent_tool_result(&value)
        })
    });

    let mut session = crate::core::tools::tool_definition_wrapper::into_session_definition(
        ExecutableTool::new(definition, execute),
    );
    session.source = ToolSource::Extension(spec.owner.clone());
    session
}

/// The runtime's result for an extension tool's answer.
///
/// An extension's `execute` returns dpi's `AgentToolResult` as an object literal: `content` is the
/// blocks the model sees, and `details`, `structuredContent`, `usage`, `isError` and `terminate` are
/// the optional members. The original passes the object through untouched and the agent loop reads
/// `isError === true`; here the members are read one by one because the wire shape is camelCase and
/// [`AgentToolResult`]'s serde shape is not.
///
/// # Errors
///
/// A result that is not an object, or whose `content` is not a block list, is the extension's bug:
/// the original would hand the malformed value to the transcript, where the missing content surfaces
/// as an empty result. Reporting it as a tool failure names the extension instead.
fn agent_tool_result(value: &JsonValue) -> Result<AgentToolResult, ToolFailure> {
    let text = value.to_json_text();
    let object: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| ToolFailure::new(format!("the tool result was not JSON: {error}")))?;
    let serde_json::Value::Object(object) = object else {
        return Err(ToolFailure::new(
            "a tool's result must be an object with a `content` array",
        ));
    };
    let content = match object.get("content") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(content) => {
            serde_json::from_value::<Vec<dpi_ai_core::content::UserContentBlock>>(content.clone())
                .map_err(|error| {
                ToolFailure::new(format!(
                    "the tool result's `content` is not a block list: {error}"
                ))
            })?
        }
    };
    Ok(AgentToolResult {
        content,
        details: object
            .get("details")
            .map(|value| JsonValue::from(value.clone())),
        structured_content: object
            .get("structuredContent")
            .map(|value| JsonValue::from(value.clone())),
        usage: object
            .get("usage")
            .and_then(|usage| serde_json::from_value(usage.clone()).ok()),
        is_error: object.get("isError").and_then(serde_json::Value::as_bool),
        terminate: object.get("terminate").and_then(serde_json::Value::as_bool),
    })
}

/// Takes the runner's accumulated failures, leaving it clean for the next dispatch.
fn take_errors(runner: &mut ExtensionRunner) -> Vec<ExtensionError> {
    let errors = runner.errors().to_vec();
    runner.clear_errors();
    errors
}

/// Surfaces one handler failure where the mode can show it.
///
/// The interactive renderer owns the terminal: a line printed there lands on top of a frame it
/// believes is already correct, so it repaints nothing and the text - along with whatever composer
/// rows it covered - stays on screen. That is what blanked the composer when a `session_start`
/// handler failed. A UI host installs a sink (the original appends the failure to the chat); with
/// none installed the failure goes to the debug log instead of the screen, and a headless run prints
/// it the way the original's print mode does.
fn report_failure(mode: ExtensionMode, sink: Option<ExtensionErrorSink>, error: &ExtensionError) {
    if let Some(sink) = sink {
        sink(error);
    } else if mode == ExtensionMode::Tui {
        crate::utils::debug_log::append_debug_line(&error.to_string());
    } else {
        eprintln!("{error}");
    }
}

/// The prompt options a `before_agent_start` handler reads, from the session's view of them.
fn build_options(state: &PromptOptionsState, cwd: &str) -> BuildSystemPromptOptions {
    BuildSystemPromptOptions {
        custom_prompt: state.custom_prompt.clone(),
        force_system_prompt: state.force_system_prompt.clone(),
        selected_tools: Some(state.selected_tools.clone()),
        hidden_tools: state.hidden_tools.clone(),
        tool_snippets: state.tool_snippets.iter().cloned().collect(),
        tool_guidelines: state.tool_guidelines.iter().cloned().collect(),
        prompt_guidelines: Vec::new(),
        append_system_prompt: state.append_system_prompt.clone(),
        sections: state.sections.iter().cloned().collect(),
        cwd: cwd.to_owned(),
        context_files: Vec::new(),
        skills: Vec::new(),
    }
}

/// A branch entry as a handler reads it. `SessionEntry` is a Rust view with no `Serialize`, so the
/// fields a JavaScript handler can inspect are projected here.
fn entry_json(entry: &SessionEntry) -> JsonValue {
    let value = match entry {
        SessionEntry::Message { message, .. } => serde_json::json!({
            "type": "message", "message": serde_json::to_value(message).unwrap_or_default(),
        }),
        SessionEntry::Compaction {
            timestamp_ms,
            summary,
            usage,
            ..
        } => serde_json::json!({
            "type": "compaction", "timestamp": timestamp_ms, "summary": summary,
            "usage": serde_json::to_value(usage).unwrap_or_default(),
        }),
        SessionEntry::ThinkingLevelChange { level, .. } => serde_json::json!({
            "type": "thinking_level_change", "level": format!("{level:?}"),
        }),
        SessionEntry::ModelChange {
            provider, model_id, ..
        } => serde_json::json!({
            "type": "model_change", "provider": provider, "modelId": model_id,
        }),
        SessionEntry::ContextEdit {
            target_id,
            replacement,
            ..
        } => serde_json::json!({
            "type": "context_edit", "targetId": target_id,
            "replacement": serde_json::to_value(replacement).unwrap_or_default(),
        }),
        SessionEntry::BranchSummary { summary, usage, .. } => serde_json::json!({
            "type": "branch_summary", "summary": summary,
            "usage": serde_json::to_value(usage).unwrap_or_default(),
        }),
        SessionEntry::Usage {
            provider,
            model,
            usage,
            ..
        } => serde_json::json!({
            "type": "usage", "provider": provider, "model": model,
            "usage": serde_json::to_value(usage).unwrap_or_default(),
        }),
        SessionEntry::Other { kind, .. } => serde_json::json!({ "type": kind }),
    };
    JsonValue::from(value)
}

impl ExtensionRuntimeBinding {
    /// Runs a registered renderer for the interactive mode's synchronous render path.
    ///
    /// `try_lock`, not `lock`: this is called while a frame is being assembled, and a dispatch may
    /// hold the runner. Answering `None` then draws the default row for one frame rather than
    /// blocking the UI on a command that is still running.
    #[must_use]
    pub fn render_extension(
        &self,
        kind: &str,
        name: &str,
        payload: &dpi_ai_core::JsonValue,
        options: &dpi_ai_core::JsonValue,
    ) -> Option<dpi_ai_core::JsonValue> {
        let mut runner = self.runner.try_lock().ok()?;
        runner.render_ui(kind, name, payload, options)
    }

    /// Delivers one key sequence to a custom component (`setEditorComponent`'s editor).
    ///
    /// `None` when no extension installed one, or when the runner is busy - the caller then keeps the
    /// built-in editor, which is the original's state before `setEditorComponent` is called.
    pub fn input_extension(&self, kind: &str, input: &str) -> Option<dpi_ai_core::JsonValue> {
        let mut runner = self.runner.try_lock().ok()?;
        runner.input_ui(kind, input)
    }
}

#[async_trait]
impl ExtensionRuntime for ExtensionRuntimeBinding {
    async fn emit(
        &self,
        event: &ExtensionEvent,
        host: &dyn ExtensionHost,
    ) -> Result<Vec<ExtensionReply>, Vec<ExtensionError>> {
        // The host is the authority for what `ctx.cwd`, `ctx.mode`, `ctx.sessionManager` and
        // `ctx.model` answer, and it changes between dispatches (idle, queue depth, the selected
        // model), so the bridge is refreshed before the handlers run. Without this the context an
        // extension reads is whatever it was at load time - `ctx.model` stayed `null` for every
        // handler.
        self.host_bridge().refresh(host);
        let mut runner = self.runner.lock().await;
        runner.apply_host(host);
        let reply = runner.emit(event).await;
        let errors = take_errors(&mut runner);
        if errors.is_empty() {
            Ok(reply.into_iter().collect())
        } else {
            Err(errors)
        }
    }

    async fn cache_warming_decision(
        &self,
        event: &crate::core::cache_warmer::CacheWarmingDecisionEvent,
    ) -> crate::core::cache_warmer::CacheWarmingAction {
        let mut runner = self.runner.lock().await;
        let action = runner
            .emit_cache_warming_decision(event.action.as_str())
            .await;
        match action.as_str() {
            "warm" => crate::core::cache_warmer::CacheWarmingAction::Warm,
            "stop" => crate::core::cache_warmer::CacheWarmingAction::Stop,
            // No handler answered, so the runner echoed the action it was given.
            _ => event.action,
        }
    }

    fn has_handlers(&self, tag: &str) -> bool {
        self.runner
            .try_lock()
            .is_ok_and(|runner| runner.has_handlers(tag))
    }

    async fn emit_boundary(
        &self,
        event: &ExtensionEvent,
        host: &dyn ExtensionHost,
        preview: BoundaryPreviewFn<'_>,
    ) -> BoundaryResult {
        // The host is the authority for what `ctx.cwd`, `ctx.mode`, `ctx.sessionManager` and
        // `ctx.model` answer, and it changes between dispatches (idle, queue depth, the selected
        // model), so the bridge is refreshed before the handlers run. Without this the context an
        // extension reads is whatever it was at load time - `ctx.model` stayed `null` for every
        // handler.
        self.host_bridge().refresh(host);
        let mut runner = self.runner.lock().await;
        runner.apply_host(host);
        let result = runner
            .emit_boundary(event, |drafts| Ok(preview(drafts)))
            .await;
        self.report(take_errors(&mut runner));
        match result {
            Ok(result) => BoundaryResult {
                entries: result.entries,
                continue_run: result.continue_run,
            },
            Err(message) => {
                crate::utils::debug_log::append_debug_line(&format!(
                    "extension boundary could not be previewed: {message}"
                ));
                BoundaryResult::default()
            }
        }
    }

    async fn emit_message_end(
        &self,
        message: &AgentMessage,
        host: &dyn ExtensionHost,
    ) -> Option<AgentMessage> {
        // The host is the authority for what `ctx.cwd`, `ctx.mode`, `ctx.sessionManager` and
        // `ctx.model` answer, and it changes between dispatches (idle, queue depth, the selected
        // model), so the bridge is refreshed before the handlers run. Without this the context an
        // extension reads is whatever it was at load time - `ctx.model` stayed `null` for every
        // handler.
        self.host_bridge().refresh(host);
        let mut runner = self.runner.lock().await;
        runner.apply_host(host);
        let result = runner
            .emit_message_end(ExtensionEvent::MessageEnd {
                message: message.clone(),
            })
            .await;
        self.report(take_errors(&mut runner));
        result
    }

    async fn emit_tool_result(
        &self,
        event: &ToolResultFields<'_>,
        host: &dyn ExtensionHost,
    ) -> Option<ToolResultEdit> {
        let wire = ExtensionEvent::ToolResult {
            tool_name: event.tool_name.to_owned(),
            tool_call_id: event.tool_call_id.to_owned(),
            parent_tool_call_id: event.parent_tool_call_id.map(str::to_owned),
            input: event.input.clone(),
            content: event.content.to_vec(),
            structured_content: event.structured_content.cloned(),
            is_error: event.is_error,
            usage: event.usage.cloned(),
            details: event.details.cloned(),
        };
        // The host is the authority for what `ctx.cwd`, `ctx.mode`, `ctx.sessionManager` and
        // `ctx.model` answer, and it changes between dispatches (idle, queue depth, the selected
        // model), so the bridge is refreshed before the handlers run. Without this the context an
        // extension reads is whatever it was at load time - `ctx.model` stayed `null` for every
        // handler.
        self.host_bridge().refresh(host);
        let mut runner = self.runner.lock().await;
        runner.apply_host(host);
        let result = runner.emit_tool_result(wire).await;
        self.report(take_errors(&mut runner));
        result
    }

    async fn emit_before_agent_start(
        &self,
        trigger: &RunTrigger,
        options: &PromptOptionsState,
        host: &dyn ExtensionHost,
    ) -> BeforeAgentStartResult {
        let trigger = match trigger {
            RunTrigger::User { prompt, images } => BeforeAgentStartTrigger::User {
                prompt: prompt.clone(),
                images: images.clone(),
            },
            RunTrigger::Custom { message } => BeforeAgentStartTrigger::Custom {
                message: JsonValue::from(
                    serde_json::to_value(message.clone().to_agent_message()).unwrap_or_default(),
                ),
            },
        };
        let base = build_options(options, &self.cwd);
        // The host is the authority for what `ctx.cwd`, `ctx.mode`, `ctx.sessionManager` and
        // `ctx.model` answer, and it changes between dispatches (idle, queue depth, the selected
        // model), so the bridge is refreshed before the handlers run. Without this the context an
        // extension reads is whatever it was at load time - `ctx.model` stayed `null` for every
        // handler.
        self.host_bridge().refresh(host);
        let mut runner = self.runner.lock().await;
        runner.apply_host(host);
        let outcome = runner.emit_before_agent_start(trigger, &base).await;
        self.report(take_errors(&mut runner));

        let forced = outcome.options.force_system_prompt;
        let mut state = options.clone();
        state.force_system_prompt = forced.clone();
        BeforeAgentStartResult {
            message: outcome.messages.into_iter().last(),
            system_prompt: forced,
            system_prompt_options: state,
        }
    }

    async fn emit_input(
        &self,
        text: &str,
        images: &[dpi_ai_core::ImageContent],
        source: &str,
        streaming_behavior: Option<&str>,
        host: &dyn ExtensionHost,
    ) -> InputDecision {
        let source = match source {
            "rpc" => InputSource::Rpc,
            "extension" => InputSource::Extension,
            _ => InputSource::Interactive,
        };
        // The host is the authority for what `ctx.cwd`, `ctx.mode`, `ctx.sessionManager` and
        // `ctx.model` answer, and it changes between dispatches (idle, queue depth, the selected
        // model), so the bridge is refreshed before the handlers run. Without this the context an
        // extension reads is whatever it was at load time - `ctx.model` stayed `null` for every
        // handler.
        self.host_bridge().refresh(host);
        let mut runner = self.runner.lock().await;
        runner.apply_host(host);
        let decision = runner
            .emit_input(text, images, source, streaming_behavior)
            .await;
        self.report(take_errors(&mut runner));
        decision
    }

    async fn emit_before_compact(
        &self,
        preparation: &CompactionPreparation,
        branch: &[SessionEntry],
        custom_instructions: Option<&str>,
        reason: &str,
        will_retry: bool,
        host: &dyn ExtensionHost,
    ) -> BeforeCompactResult {
        let event = ExtensionEvent::SessionBeforeCompact {
            tokens_before: JsNumber::new(preparation.tokens_before),
            preparation: serde_json::json!({
                "firstKeptEntryId": preparation.first_kept_entry_id,
                "messagesToSummarize": serde_json::to_value(&preparation.messages_to_summarize)
                    .unwrap_or_default(),
                "turnPrefixMessages": serde_json::to_value(&preparation.turn_prefix_messages)
                    .unwrap_or_default(),
                "isSplitTurn": preparation.is_split_turn,
                "previousSummary": preparation.previous_summary,
            })
            .into(),
            branch_entries: branch.iter().map(entry_json).collect(),
            custom_instructions: custom_instructions.map(str::to_owned),
            reason: reason.to_owned(),
            will_retry,
        };
        // The host is the authority for what `ctx.cwd`, `ctx.mode`, `ctx.sessionManager` and
        // `ctx.model` answer, and it changes between dispatches (idle, queue depth, the selected
        // model), so the bridge is refreshed before the handlers run. Without this the context an
        // extension reads is whatever it was at load time - `ctx.model` stayed `null` for every
        // handler.
        self.host_bridge().refresh(host);
        let mut runner = self.runner.lock().await;
        runner.apply_host(host);
        let reply = runner.emit(&event).await;
        self.report(take_errors(&mut runner));
        match reply {
            Some(ExtensionReply::BeforeCompact(edit)) => BeforeCompactResult {
                cancel: edit.cancel,
                compaction: edit.into_handler_compaction(),
            },
            _ => BeforeCompactResult::default(),
        }
    }

    async fn emit_before_tree(
        &self,
        target_id: &str,
        old_leaf_id: Option<&str>,
        common_ancestor_id: Option<&str>,
        entries_to_summarize: &[SessionEntry],
        user_wants_summary: bool,
        host: &dyn ExtensionHost,
    ) -> BeforeTreeResult {
        let event = ExtensionEvent::SessionBeforeTree {
            entry_id: Some(target_id.to_owned()),
            preparation: serde_json::json!({
                "oldLeafId": old_leaf_id,
                "commonAncestorId": common_ancestor_id,
                "entriesToSummarize": entries_to_summarize.iter().map(entry_json)
                    .collect::<Vec<JsonValue>>(),
                "userWantsSummary": user_wants_summary,
            })
            .into(),
        };
        // The host is the authority for what `ctx.cwd`, `ctx.mode`, `ctx.sessionManager` and
        // `ctx.model` answer, and it changes between dispatches (idle, queue depth, the selected
        // model), so the bridge is refreshed before the handlers run. Without this the context an
        // extension reads is whatever it was at load time - `ctx.model` stayed `null` for every
        // handler.
        self.host_bridge().refresh(host);
        let mut runner = self.runner.lock().await;
        runner.apply_host(host);
        let reply = runner.emit(&event).await;
        self.report(take_errors(&mut runner));
        match reply {
            Some(ExtensionReply::BeforeTree(edit)) => BeforeTreeResult {
                cancel: edit.cancel,
                summary: edit.handler_summary,
                custom_instructions: edit.custom_instructions,
                replace_instructions: edit.replace_instructions,
                label: edit.label,
            },
            _ => BeforeTreeResult::default(),
        }
    }

    async fn emit_resources_discover(
        &self,
        cwd: &str,
        reason: &str,
        host: &dyn ExtensionHost,
    ) -> ResourcePaths {
        let reason = if reason == "reload" {
            DiscoverReason::Reload
        } else {
            DiscoverReason::Startup
        };
        // The host is the authority for what `ctx.cwd`, `ctx.mode`, `ctx.sessionManager` and
        // `ctx.model` answer, and it changes between dispatches (idle, queue depth, the selected
        // model), so the bridge is refreshed before the handlers run. Without this the context an
        // extension reads is whatever it was at load time - `ctx.model` stayed `null` for every
        // handler.
        self.host_bridge().refresh(host);
        let mut runner = self.runner.lock().await;
        runner.apply_host(host);
        let paths = runner.emit_resources_discover(cwd, reason).await;
        self.report(take_errors(&mut runner));
        paths
    }

    fn command(&self, name: &str) -> Option<RegisteredCommand> {
        self.commands()
            .into_iter()
            .find(|command| command.name == name)
    }

    fn commands(&self) -> Vec<RegisteredCommand> {
        // The registration table is the bridge's, which only grows, so this answers whether or not a
        // dispatch is in flight; what it cannot answer is a command a handler registers mid-dispatch,
        // which the session asks about on its own turn anyway.
        let runner = Arc::clone(&self.runner);
        crate::core::extensions::runner::resolve_commands(&self.host_bridge().commands())
            .into_iter()
            .map(|resolved| RegisteredCommand {
                name: resolved.invocation_name,
                description: resolved.description,
                source: "extension".to_owned(),
                source_info: self.source_info_for(&resolved.owner),
                handler: command_handler(
                    Arc::clone(&runner),
                    resolved.owner.clone(),
                    resolved.name.clone(),
                ),
                // The completer lives on the bridge's table, keyed by the extension that registered
                // it and the name it registered, so the palette row asks its own extension.
                argument_completions: crate::extensions::js::completions::get(
                    &resolved.owner,
                    &resolved.name,
                ),
            })
            .collect()
    }

    fn registered_tools(&self) -> Vec<ToolDefinition> {
        // An extension's tools are described on the bridge and executed through the extension that
        // owns them, which is why each definition's `execute` carries a handle to the runner: the
        // body is a JavaScript function on the extension's thread, not a Rust closure.
        let runner = Arc::clone(&self.runner);
        let mut tools: Vec<ToolDefinition> = Vec::new();
        for spec in self.host_bridge().tools() {
            // dpi's `getAllRegisteredTools()` keeps the first registration per name, so two extensions
            // that declare one name do not produce two declarations the model cannot tell apart.
            if tools.iter().any(|existing| existing.name() == spec.name) {
                continue;
            }
            tools.push(registered_tool_definition(&spec, Arc::clone(&runner)));
        }
        tools
    }

    fn flag_values(&self) -> Vec<(String, JsonValue)> {
        // `getFlagValues()`: every registered flag's effective value, in registration order, with the
        // command line's overrides already applied to the bridge the extensions read.
        self.host_bridge().effective_flag_values()
    }

    fn mcp_servers(&self) -> Vec<crate::mcp_servers::RegisteredMcpServer> {
        self.mcp_servers.list()
    }

    fn notify_extension(&self, message: &str, level: &str) -> bool {
        ExtensionRuntimeBinding::notify_extension(self, message, level)
    }

    fn report_error(&self, error: ExtensionError) {
        let sink = self
            .error_sink
            .lock()
            .expect("the error sink mutex is never poisoned")
            .clone();
        report_failure(self.mode, sink, &error);
    }

    fn invalidate(&self, _reason: &str) {
        if let Ok(mut runner) = self.runner.try_lock() {
            runner.clear_errors();
        }
    }

    fn report_unhandled_mcp_servers(&self) {
        // `reportUnhandledMcpServers`: when no loaded extension handles `mcp_servers_change`, nothing
        // connects the servers an extension registered, so each one is reported once. With the
        // built-in MCP extension loaded it handles the event (a compiled extension reports a handler
        // for every tag), so this stays silent - which is the case in every session that has MCP.
        if self.has_handlers("mcp_servers_change") {
            return;
        }
        for server in self.mcp_servers.list() {
            let mut reported = self
                .reported_mcp_servers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !reported.insert(server.name.clone()) {
                continue;
            }
            self.report_error(ExtensionError::new(
                server.extension_path,
                "register_mcp_server",
                format!(
                    "MCP server \"{}\" is registered, but no loaded extension connects MCP servers; \
                     another extension may have replaced the built-in MCP support",
                    server.name
                ),
            ));
        }
    }

    fn mode(&self) -> ExtensionMode {
        self.mode
    }
}

/// `bindCore`'s provider step: installs every provider an extension registered while loading.
///
/// Returns the failures, in registration order, as `(name, message)`; the caller reports them.
#[must_use]
pub fn install_queued_provider_registrations(
    binding: &ExtensionRuntimeBinding,
    runtime: &crate::core::model_runtime::ModelRuntime,
) -> Vec<(String, String)> {
    let mut failures = Vec::new();
    for registration in binding.take_provider_registrations() {
        let config = match dpi_ai_core::JsonValue::parse(&registration.config) {
            Ok(config) => config,
            Err(error) => {
                failures.push((
                    registration.name,
                    format!("invalid provider config: {error}"),
                ));
                continue;
            }
        };
        if let Err(message) = runtime.register_provider(&registration.name, config) {
            failures.push((registration.name, message));
        }
    }
    // `registerVirtualModel`: the catalog entry is data, the router is a function. The entry is built
    // here; the router is the handle the extension's thread installed, so a definition whose route
    // has no live handle is named rather than installed with a router that cannot answer.
    for definition in binding.take_virtual_model_registrations() {
        if let Err(message) = install_virtual_model(runtime, &definition) {
            let id = dpi_ai_core::JsonValue::parse(&definition)
                .ok()
                .and_then(|value| {
                    value
                        .get("id")
                        .and_then(|id| id.as_str())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "?".to_owned());
            failures.push((id, message));
        }
    }
    failures
}

/// Installs one `registerVirtualModel` definition, `bindCore`'s virtual-model step.
///
/// The original stores the definition and lets the runtime call its `route`. Here the definition
/// crossed as JSON with the function replaced by a marker, so the router is a closure over the
/// bridge's handle: it serializes the request, asks the extension's VM, and parses the `ModelRoute`
/// the script answered.
fn install_virtual_model(
    runtime: &crate::core::model_runtime::ModelRuntime,
    definition_text: &str,
) -> Result<(), String> {
    let definition_json =
        dpi_ai_core::JsonValue::parse(definition_text).map_err(|error| format!("{error}"))?;
    let definition = virtual_model_definition(&definition_json)?;
    let provider = definition.provider.clone();
    let id = definition.id.clone();
    let catalog_entry = crate::core::virtual_models::create_virtual_model(&definition);
    let Some(handle) = crate::extensions::js::provider_bridge::virtual_route(&provider, &id) else {
        return Err(format!(
            "virtual model \"{id}\": its route is a function the extension that registered it can no \
             longer call"
        ));
    };
    let route_provider = provider.clone();
    let route_id = id.clone();
    let route = move |request: &crate::core::model_runtime::VirtualRouteRequest| {
        virtual_route_call(&handle, &route_provider, &route_id, request)
    };
    runtime.register_virtual_model(
        &provider,
        crate::core::model_runtime::VirtualModelRegistration::new(catalog_entry, route),
    )
}

/// The definition a registration declares, in the members the catalog entry is built from.
fn virtual_model_definition(
    definition: &dpi_ai_core::JsonValue,
) -> Result<crate::core::virtual_models::VirtualModelDefinition, String> {
    let provider = definition
        .get("provider")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "virtual model: \"provider\" is required".to_owned())?;
    let id = definition
        .get("id")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "virtual model: \"id\" is required".to_owned())?;
    let name = definition
        .get("name")
        .and_then(|value| value.as_str())
        .ok_or_else(|| format!("virtual model {provider}/{id}: \"name\" is required"))?;
    let mut parsed = crate::core::virtual_models::VirtualModelDefinition::new(provider, id, name);
    if let Some(levels) = definition
        .get("thinkingLevels")
        .and_then(|value| value.as_array())
    {
        parsed.thinking_levels = Some(
            levels
                .iter()
                .filter_map(|level| level.as_str())
                .filter_map(|level| {
                    serde_json::from_value::<dpi_ai_core::ModelThinkingLevel>(
                        serde_json::Value::String(level.to_owned()),
                    )
                    .ok()
                })
                .collect(),
        );
    }
    parsed.context_window = definition
        .get("contextWindow")
        .and_then(|value| value.as_number())
        .map(dpi_ai_core::JsNumber::get);
    parsed.max_tokens = definition
        .get("maxTokens")
        .and_then(|value| value.as_number())
        .map(dpi_ai_core::JsNumber::get);
    if let Some(input) = definition.get("input").and_then(|value| value.as_array()) {
        parsed.input = Some(
            input
                .iter()
                .filter_map(|modality| modality.as_str())
                .filter_map(|modality| {
                    serde_json::from_value::<dpi_ai_core::ModelInputModality>(
                        serde_json::Value::String(modality.to_owned()),
                    )
                    .ok()
                })
                .collect(),
        );
    }
    Ok(parsed)
}

/// One router call into the extension's VM, translated to the port's `VirtualRoute`.
fn virtual_route_call(
    handle: &crate::extensions::js::provider_bridge::ProviderMember,
    provider: &str,
    id: &str,
    request: &crate::core::model_runtime::VirtualRouteRequest,
) -> crate::core::model_runtime::VirtualRoute {
    let mut object = dpi_ai_core::JsonObject::new();
    object.insert("model", model_json(&request.model));
    object.insert(
        "thinkingLevel",
        dpi_ai_core::JsonValue::String(
            crate::core::virtual_models::level_name(request.thinking_level).to_owned(),
        ),
    );
    object.insert(
        "reason",
        dpi_ai_core::JsonValue::String(request.reason.as_str().to_owned()),
    );
    if let Some((previous, level)) = &request.previous {
        let mut entry = dpi_ai_core::JsonObject::new();
        entry.insert("model", model_json(previous));
        if let Some(level) = level {
            entry.insert(
                "thinkingLevel",
                dpi_ai_core::JsonValue::String(
                    crate::core::virtual_models::level_name(*level).to_owned(),
                ),
            );
        }
        object.insert("previous", dpi_ai_core::JsonValue::Object(entry));
    }
    if let Some(failed) = &request.failed {
        object.insert("failed", model_json(failed));
    }
    if let Ok(messages) = serde_json::to_value(&request.messages) {
        object.insert("messages", dpi_ai_core::JsonValue::from(messages));
    }
    let arguments = dpi_ai_core::JsonValue::Array(vec![dpi_ai_core::JsonValue::Object(object)]);
    let answer = handle(&arguments).unwrap_or_else(|message| {
        panic!("virtual model {provider}/{id}: its route failed: {message}")
    });
    let model = answer
        .get("model")
        .and_then(|value| serde_json::to_value(value).ok())
        .and_then(|value| serde_json::from_value::<dpi_ai_core::Model>(value).ok());
    let level = answer
        .get("thinkingLevel")
        .and_then(|value| value.as_str())
        .and_then(|level| {
            serde_json::from_value::<dpi_ai_core::ModelThinkingLevel>(serde_json::Value::String(
                level.to_owned(),
            ))
            .ok()
        })
        .unwrap_or(request.thinking_level);
    let state = answer.get("state").cloned();
    let model = model.unwrap_or_else(|| {
        panic!("virtual model {provider}/{id}: its route answered no physical model")
    });
    crate::core::model_runtime::VirtualRoute {
        model,
        thinking_level: level,
        state,
    }
}

/// A model as the JSON an extension reads, which is the same shape `ctx.model` answers.
fn model_json(model: &dpi_ai_core::Model) -> dpi_ai_core::JsonValue {
    serde_json::to_value(model)
        .map(dpi_ai_core::JsonValue::from)
        .unwrap_or(dpi_ai_core::JsonValue::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command table copied onto itself would suffix every name (`zzprobe:1`, `zzprobe:2`) and the
    /// session's `command("zzprobe")` lookup would find nothing - which is how `/zzprobe` reached the
    /// model as prompt text. A runner that shares the binding's bridge must not replay at all.
    #[test]
    fn replaying_a_shared_bridge_does_not_duplicate_commands() {
        let directory =
            std::env::temp_dir().join(format!("dpi-command-replay-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let extension = directory.join("probe.js");
        std::fs::write(
            &extension,
            r#"export default function (dpi) { dpi.registerCommand("zzprobe", { description: "probe" }); }"#,
        )
        .unwrap();
        let runtime = ExtensionRuntimeBinding::from_paths_in(
            &directory,
            &directory,
            ExtensionMode::Tui,
            &[extension.to_string_lossy().into_owned()],
        );
        let commands = runtime.commands();
        assert_eq!(
            commands.len(),
            1,
            "one registration answers one command, got {:?}",
            commands
                .iter()
                .map(|command| &command.name)
                .collect::<Vec<_>>()
        );
        assert_eq!(commands[0].name, "zzprobe");
        assert_eq!(commands[0].description, "probe");
        assert!(runtime.command("zzprobe").is_some());

        // The interface a compiled built-in joins does the same replay; it must not add a second row.
        runtime.with_runner_locked(|runner| {
            runner.bridge().register_command(
                "builtin:probe".to_owned(),
                "probe".to_owned(),
                "built in".to_owned(),
            );
        });
        let names: Vec<String> = runtime
            .commands()
            .into_iter()
            .map(|command| command.name)
            .collect();
        assert_eq!(names, ["zzprobe", "probe"]);
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// An extension installed from an npm package reports that package and the scope it was
    /// installed under, which is the tag the palette shows: `[u:npm:pi-goal-x]`, not `[t]`.
    #[test]
    fn a_registered_command_carries_its_packages_provenance() {
        let root =
            std::env::temp_dir().join(format!("dpi-extension-provenance-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("project");
        let agent = root.join("agent");
        let package = agent
            .join("npm")
            .join("node_modules")
            .join("pi-goal-x")
            .join("extensions");
        std::fs::create_dir_all(&package).unwrap();
        let path = package.join("goal.js");
        std::fs::write(
            &path,
            r#"export default function (dpi) { dpi.registerCommand("goal", { description: "Draft a regular goal" }); }"#,
        )
        .unwrap();
        let path = path.to_string_lossy().into_owned();
        let runtime = ExtensionRuntimeBinding::from_paths_in(
            &project,
            &agent,
            ExtensionMode::Tui,
            std::slice::from_ref(&path),
        );
        assert!(
            runtime.load_errors().is_empty(),
            "{:?}",
            runtime.load_errors()
        );

        let command = runtime.command("goal").expect("the command is registered");
        assert_eq!(command.source_info.source, "npm:pi-goal-x");
        assert_eq!(command.source_info.scope, SourceScope::User);
        assert_eq!(command.source_info.origin, SourceOrigin::Package);
        assert_eq!(
            crate::core::source_info::get_autocomplete_source_tag(&command.source_info).as_deref(),
            Some("u:npm:pi-goal-x")
        );

        // A tool the same extension registered resolves through the same record: its
        // `ToolSource::Extension(owner)` names this path.
        assert_eq!(runtime.source_info_for_owner(&path).source, "npm:pi-goal-x");

        // A project-scoped package is the project's, so the tag's prefix is `p`.
        let project_package = project
            .join(crate::config::DEFAULT_CONFIG_DIR_NAME)
            .join("npm")
            .join("node_modules")
            .join("pi-subagents")
            .join("extensions");
        std::fs::create_dir_all(&project_package).unwrap();
        let project_path = project_package.join("agents.js");
        std::fs::write(
            &project_path,
            r#"export default function (dpi) { dpi.registerCommand("agents", { description: "List agents" }); }"#,
        )
        .unwrap();
        let runtime = ExtensionRuntimeBinding::from_paths_in(
            &project,
            &agent,
            ExtensionMode::Tui,
            &[project_path.to_string_lossy().into_owned()],
        );
        let command = runtime
            .command("agents")
            .expect("the command is registered");
        assert_eq!(command.source_info.source, "npm:pi-subagents");
        assert_eq!(command.source_info.scope, SourceScope::Project);
        assert_eq!(
            crate::core::source_info::get_autocomplete_source_tag(&command.source_info).as_deref(),
            Some("p:npm:pi-subagents")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// An extension declared directly in the agent directory's `extensions` directory is the user's
    /// own, which the palette tags with the bare `u`; a host holding the loader's exact record - a
    /// repository installed at a ref, whose checkout directory does not carry the ref - replaces it.
    #[test]
    fn a_local_user_extension_is_the_bare_scope_and_a_host_can_replace_the_record() {
        let root = std::env::temp_dir().join(format!("dpi-extension-user-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("project");
        let agent = root.join("agent");
        let extensions = agent.join("extensions");
        std::fs::create_dir_all(&extensions).unwrap();
        let path = extensions.join("sudo.js");
        std::fs::write(
            &path,
            r#"export default function (dpi) { dpi.registerCommand("sudo", { description: "Run as root" }); }"#,
        )
        .unwrap();
        let path = path.to_string_lossy().into_owned();
        let runtime = ExtensionRuntimeBinding::from_paths_in(
            &project,
            &agent,
            ExtensionMode::Tui,
            std::slice::from_ref(&path),
        );
        let command = runtime.command("sudo").expect("the command is registered");
        assert_eq!(command.source_info.scope, SourceScope::User);
        assert_eq!(
            crate::core::source_info::get_autocomplete_source_tag(&command.source_info).as_deref(),
            Some("u")
        );

        // The resource loader's record wins over the binding's reading of the path.
        runtime.attach_source_infos([(
            path.clone(),
            SourceInfo {
                path: path.clone(),
                source: "git:github.com/acme/tools@v1".to_owned(),
                scope: SourceScope::User,
                origin: SourceOrigin::Package,
                base_dir: None,
                changelog_path: None,
            },
        )]);
        let command = runtime
            .command("sudo")
            .expect("the command is still registered");
        assert_eq!(
            crate::core::source_info::get_autocomplete_source_tag(&command.source_info).as_deref(),
            Some("u:git:github.com/acme/tools@v1")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn untrusted_project_loads_only_global_extensions() {
        let root = std::env::temp_dir().join(format!("dpi-extension-trust-{}", std::process::id()));
        let project = root.join("project");
        let agent = root.join("agent");
        let local = project
            .join(crate::config::DEFAULT_CONFIG_DIR_NAME)
            .join("extensions");
        let global = agent.join("extensions");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(local.join("local.js"), "export default 42;").unwrap();
        std::fs::write(global.join("global.js"), "export default 42;").unwrap();
        let runtime =
            ExtensionRuntimeBinding::discover_untrusted(&project, &agent, ExtensionMode::Tui);
        assert_eq!(runtime.load_errors().len(), 1);
        assert!(runtime.load_errors()[0].path.ends_with("global.js"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
