// `core/extensions/loader.ts`: what a caller can observe about loading extensions.
//
// The original module is a Node module loader. Its middle is `jiti`, which compiles a `.ts` file and
// imports it; that part has no Rust counterpart and is not ported. What a caller can observe around it
// is, and that is what this file carries:
//
//   * **Discovery order and precedence** - `discoverAndLoadExtensions` scans `<cwd>/.pi/extensions`, then
//     `<agent_dir>/extensions`, then the configured paths, de-duplicated by the path each entry resolves
//     to. The scan itself lives in `crate::extensions::js::registry`, which already ports
//     `discoverExtensionsInDir` and `resolveExtensionEntries`; this module composes it in the original's
//     order rather than scanning twice.
//   * **Manifest handling** - a `package.json` whose `pi.extensions` array names entry points wins over
//     `index.ts`/`index.js`, and an entry that does not exist is dropped rather than failing the package.
//     That rule is in `registry::resolve_extension_entries` for the same reason.
//   * **Per-extension error isolation and reporting** - one extension's failure becomes an
//     [`ExtensionLoadError`] against its path and the load continues. Both message shapes are the
//     original's: `Extension does not export a valid factory function: <path>` and
//     `Failed to load extension: <message>`.
//   * **Keying and naming** - an extension's `path` is the path as given (what a diagnostic quotes),
//     `resolved_path` is it resolved against the loader's cwd, and its `source_info` is where the startup
//     list reads its label from.
//   * **Enable/disable state** - *not* here. `loader.ts` loads exactly the paths it is handed; which paths
//     those are is `resource-loader.ts`'s decision (`enabled` per resolved path, `--no-extensions`, the
//     `-e`/`-builtin:` overrides), and the two members `types.ts` puts on an inline extension (`hidden`,
//     `replaceable`) are what an inline extension itself contributes to it. A caller disables an extension
//     by not passing its path, which is also the original's contract.
//   * **The handoff to the engine** - a JavaScript file is read and evaluated by the QuickJS engine in
//     `crate::extensions::js::engine`. The original hands the file to jiti; the port hands its text to a
//     VM. An ES module is compiled and linked as one (QuickJS calls the loader in
//     `extensions/js/module_loader.rs` for every specifier), and a CommonJS file goes through the
//     wrapper `modules.js` installs. **Type erasure is not transpilation**: a `.ts` extension is
//     reduced to JavaScript by `type_erasure.rs`, so one whose body is JavaScript loads and one that
//     relies on `enum`, a runtime namespace, a parameter property or a decorator fails with the
//     eraser's message naming the construct rather than producing a wrong result.
//
// ## The API object
//
// `createExtensionAPI` builds the object an extension's factory receives. The original builds one object
// of 40 closures over mutable maps; the port builds [`ExtensionApi`], which writes registrations into the
// extension's [`LoadedExtension`] and forwards actions to the runtime's bound [`ExtensionActions`]. The one
// structural difference is at [`ExtensionApi::on`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use pi_ai::provider_registry::Provider;
use pi_ai_core::{JsonValue, Model, ThinkingLevel};
use pi_tui::keys::KeyId;

use crate::core::agent_session::extensions::{CommandFuture, CommandHandler, RegisteredCommand};
use crate::core::agent_session::tools::ToolInfo;
use crate::core::exec::{ExecOptions, ExecResult, exec_command};
use crate::core::extensions::types::{
    ExtensionFactory, ExtensionFlag, ExtensionLoadError, ExtensionLoadWarning,
    ExtensionRuntimeState, ExtensionShortcut, ExtensionVirtualModel, FlagValue, InlineExtension,
    LoadExtensionsResult, LoadedExtension, OutgoingMessage, ProviderConfig,
    RUNTIME_NOT_INITIALIZED, RUNTIME_NOT_INITIALIZED_PROMISE, SendMessageOptions,
    SendUserMessageOptions, ShortcutFuture, ShortcutHandler, TrackedSubscription,
};
use crate::core::source_info::{
    SourceInfo, SyntheticSourceInfoOptions, create_synthetic_source_info,
    get_synthetic_path_source, is_synthetic_path,
};
use crate::event_bus::{EventBus, EventHandler};
use crate::extensions::js::api::{FlagSpec, HostBridge};
use crate::extensions::js::engine::{JsExtension, JsLoadError};
use crate::extensions::js::type_erasure::erase_extension_source;
use crate::extensions::markdown::{
    MARKDOWN_MESSAGE_TYPES, MarkdownMessageType, MarkdownTransformer,
};
use crate::extensions::tool_definition::ToolDefinition;
use crate::extensions::{ExtensionHost, ExtensionMode};
use crate::mcp_servers::RegisteredMcpServer;
use crate::messages::MessageContent;
use crate::settings_manager::Settings;
use crate::utils::paths::{PathInputOptions, resolve_path};

/// The event bus a load run shares, as a handle two threads may hold.
///
/// `EventBus` itself has no `Send + Sync` supertraits, so the bound is stated where the concrete handle is
/// made rather than added to the trait another module owns.
pub type SharedEventBus = Arc<dyn EventBus + Send + Sync>;

/// A runtime with the original's pre-bind state, `createExtensionRuntime`.
///
/// Every action method reports [`RUNTIME_NOT_INITIALIZED`] until the runner's equivalent of `bindCore()`,
/// [`ExtensionRuntimeState::bind`], installs them; `registerProvider` and `registerVirtualModel` queue
/// instead of failing, because a factory registering a provider while loading is the documented use.
#[must_use]
pub fn create_extension_runtime() -> Arc<ExtensionRuntimeState> {
    Arc::new(ExtensionRuntimeState::new())
}

/// The object an extension's factory receives, `ExtensionAPI`.
///
/// Registrations are written into this extension's record; actions are forwarded to the shared runtime.
/// Between them sits the original's three-state machine: while the factory runs the extension is *loading*
/// and a runtime change is queued, afterwards it is *active* and a change applies at once, and if the
/// factory throws it is *failed* and every later call reports that the API is dead.
pub struct ExtensionApi {
    path: String,
    cwd: String,
    runtime: Arc<ExtensionRuntimeState>,
    event_bus: SharedEventBus,
    inner: Mutex<ApiState>,
}

/// What the API has recorded so far, and what is waiting for the commit.
struct ApiState {
    phase: Phase,
    handlers: Vec<String>,
    tools: Vec<String>,
    commands: Vec<RegisteredCommand>,
    flags: Vec<ExtensionFlag>,
    shortcuts: Vec<ExtensionShortcut>,
    message_renderers: Vec<String>,
    entry_renderers: Vec<String>,
    markdown_transformer: Option<(MarkdownTransformer, Vec<MarkdownMessageType>)>,
    /// Flag defaults declared during loading, which the commit applies.
    pending_flag_values: Vec<(String, FlagValue)>,
    /// Runtime changes queued during loading, which the commit applies.
    pending_changes: Vec<PendingChange>,
    /// The slots of the event-bus subscriptions made during loading, which a discarded factory removes.
    loading_slots: Vec<usize>,
}

impl ApiState {
    fn new() -> Self {
        Self {
            phase: Phase::Loading,
            handlers: Vec::new(),
            tools: Vec::new(),
            commands: Vec::new(),
            flags: Vec::new(),
            shortcuts: Vec::new(),
            message_renderers: Vec::new(),
            entry_renderers: Vec::new(),
            markdown_transformer: None,
            pending_flag_values: Vec::new(),
            pending_changes: Vec::new(),
            loading_slots: Vec::new(),
        }
    }
}

/// Where one extension's API is in its life, `state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The factory is running.
    Loading,
    /// The factory returned; registrations are live.
    Active,
    /// The factory threw; the API answers every call with a failure.
    Failed,
}

/// A runtime change queued during loading, applied once the factory returns.
///
/// A tagged union rather than a list of closures: this is state that outlives the call that queued it, and
/// a closure would make the queue impossible to inspect.
enum PendingChange {
    RegisterProvider {
        name: String,
        config: ProviderConfig,
    },
    RegisterNativeProvider(Provider),
    UnregisterProvider(String),
    RegisterVirtualModel(ExtensionVirtualModel),
    UnregisterVirtualModel {
        provider: String,
        id: String,
    },
}

impl ExtensionApi {
    /// The API for one extension, `createExtensionAPI`'s result.
    #[must_use]
    pub fn new(
        path: &str,
        cwd: &str,
        runtime: Arc<ExtensionRuntimeState>,
        event_bus: SharedEventBus,
    ) -> Self {
        Self {
            path: path.to_owned(),
            cwd: cwd.to_owned(),
            runtime,
            event_bus,
            inner: Mutex::new(ApiState::new()),
        }
    }

    /// The extension's path, which every error message quotes.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The directory `exec` and relative paths resolve against.
    #[must_use]
    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    /// Declares that this extension handles `tag`, `api.on(event, handler)`.
    ///
    /// The one structural difference in this file. The original registers a handler function, because a
    /// JavaScript extension has no other place to keep one. A compiled extension's handler body is its
    /// [`crate::extensions::Extension`] implementation, which the runner reaches through `on_event_at`, so
    /// the only thing left to register is the tag. The consequence is one handler per event per compiled
    /// extension where the original allows several; a handler that wants two behaviours dispatches on the
    /// event it receives.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn on(&self, tag: &str) -> Result<(), String> {
        self.assert_active()?;
        let mut state = self.lock();
        if !state.handlers.iter().any(|existing| existing == tag) {
            state.handlers.push(tag.to_owned());
        }
        Ok(())
    }

    /// Registers a tool, `registerTool`.
    ///
    /// # Errors
    ///
    /// A parameter schema that is not an object, with the original's message: `Tool "<name>" registered by
    /// extension "<path>" must define an object parameter schema.` No provider can send an argument list
    /// against any other kind, which is why Pi refuses it at registration.
    pub fn register_tool(&self, tool: &ToolDefinition) -> Result<(), String> {
        self.assert_active()?;
        if !matches!(tool.parameters, crate::typebox::Schema::Object { .. }) {
            return Err(format!(
                "Tool \"{}\" registered by extension \"{}\" must define an object parameter schema.",
                tool.name, self.path
            ));
        }
        self.lock().tools.push(tool.name.clone());
        Ok(())
    }

    /// Registers a command, `registerCommand`.
    ///
    /// # Errors
    ///
    /// An empty name, with the original's message: `Command registered by extension "<path>" must have a
    /// non-empty string name. Use pi.registerCommand("name", { description, handler }).`
    pub fn register_command(
        &self,
        name: &str,
        description: Option<&str>,
        handler: CommandHandler,
    ) -> Result<(), String> {
        self.assert_active()?;
        if name.is_empty() {
            return Err(format!(
                "Command registered by extension \"{}\" must have a non-empty string name. Use pi.registerCommand(\"name\", {{ description, handler }}).",
                self.path
            ));
        }
        self.lock().commands.push(RegisteredCommand {
            name: name.to_owned(),
            description: description.unwrap_or_default().to_owned(),
            source: "extension".to_owned(),
            // Replaced with the extension's own provenance at commit: the API knows the path it was
            // created with, not the directory the loader resolved it against.
            source_info: crate::core::source_info::SourceInfo {
                path: self.path.clone(),
                source: "local".to_owned(),
                scope: crate::core::source_info::SourceScope::Temporary,
                origin: crate::core::source_info::SourceOrigin::TopLevel,
                base_dir: None,
                changelog_path: None,
            },
            handler,
            // This API object is the Rust-side one: a command registered through it has no VM
            // completer, so the palette row offers none.
            argument_completions: None,
        });
        Ok(())
    }

    /// Registers a keyboard shortcut, `registerShortcut`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn register_shortcut(&self, shortcut: ExtensionShortcut) -> Result<(), String> {
        self.assert_active()?;
        self.lock().shortcuts.push(shortcut);
        Ok(())
    }

    /// Registers a CLI flag, `registerFlag`.
    ///
    /// A default is taken only when the flag has no value yet, so the first extension to declare one wins
    /// and a later extension cannot overwrite it. That is the original's `if (!runtime.flagValues.has
    /// (name))`, and it is why two extensions may declare the same flag name at all.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn register_flag(&self, flag: ExtensionFlag) -> Result<(), String> {
        self.assert_active()?;
        let name = flag.name().to_owned();
        let default = flag.default_value();
        let mut state = self.lock();
        let loading = state.phase == Phase::Loading;
        state.flags.push(flag);
        let Some(value) = default else {
            return Ok(());
        };
        if self.runtime.has_flag(&name) {
            return Ok(());
        }
        if loading {
            if !state
                .pending_flag_values
                .iter()
                .any(|(existing, _)| *existing == name)
            {
                state.pending_flag_values.push((name, value));
            }
        } else {
            self.runtime.set_flag(&name, value);
        }
        Ok(())
    }

    /// A registered flag's value, `getFlag`. `None` for a name this extension did not register.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn get_flag(&self, name: &str) -> Result<Option<FlagValue>, String> {
        self.assert_active()?;
        let registered = self.lock().flags.iter().any(|flag| flag.name() == name);
        if !registered {
            return Ok(None);
        }
        Ok(self.runtime.flag_value(name))
    }

    /// Registers a renderer for a custom message type, `registerMessageRenderer`.
    ///
    /// The renderer itself is not kept: a custom message's renderer returns a `pi-tui` component, which is
    /// excluded with the TUI, so the record keeps the type it is keyed on - which is what the startup list
    /// and the replacement rule read.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn register_message_renderer(&self, custom_type: &str) -> Result<(), String> {
        self.assert_active()?;
        self.lock().message_renderers.push(custom_type.to_owned());
        Ok(())
    }

    /// Registers a Markdown transformer, `registerMarkdownTransformer`.
    ///
    /// The surfaces resolve here rather than at render time, which is the original's
    /// `new Set(options?.messageTypes ?? DEFAULT_MARKDOWN_MESSAGE_TYPES)`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn register_markdown_transformer(
        &self,
        transformer: MarkdownTransformer,
        message_types: Option<Vec<MarkdownMessageType>>,
    ) -> Result<(), String> {
        self.assert_active()?;
        let surfaces = message_types.unwrap_or_else(|| MARKDOWN_MESSAGE_TYPES.to_vec());
        self.lock().markdown_transformer = Some((transformer, surfaces));
        Ok(())
    }

    /// Registers a renderer for a custom entry type, `registerEntryRenderer`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn register_entry_renderer(&self, custom_type: &str) -> Result<(), String> {
        self.assert_active()?;
        self.lock().entry_renderers.push(custom_type.to_owned());
        Ok(())
    }

    /// Registers or overrides a provider by name, `registerProvider(name, config)`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports, or the model registry's refusal once bound.
    pub fn register_provider(&self, name: &str, config: ProviderConfig) -> Result<(), String> {
        self.assert_active()?;
        self.apply_runtime_change(PendingChange::RegisterProvider {
            name: name.to_owned(),
            config,
        })
    }

    /// Registers a finished provider, `registerProvider(provider)`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports, or the model registry's refusal once bound.
    pub fn register_native_provider(&self, provider: Provider) -> Result<(), String> {
        self.assert_active()?;
        self.apply_runtime_change(PendingChange::RegisterNativeProvider(provider))
    }

    /// Removes a provider registration, `unregisterProvider`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn unregister_provider(&self, name: &str) -> Result<(), String> {
        self.assert_active()?;
        self.apply_runtime_change(PendingChange::UnregisterProvider(name.to_owned()))
    }

    /// Registers a virtual model, `registerVirtualModel`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports, or the model registry's refusal once bound.
    pub fn register_virtual_model(&self, model: ExtensionVirtualModel) -> Result<(), String> {
        self.assert_active()?;
        self.apply_runtime_change(PendingChange::RegisterVirtualModel(model))
    }

    /// Removes a virtual model, `unregisterVirtualModel`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn unregister_virtual_model(&self, provider: &str, id: &str) -> Result<(), String> {
        self.assert_active()?;
        self.apply_runtime_change(PendingChange::UnregisterVirtualModel {
            provider: provider.to_owned(),
            id: id.to_owned(),
        })
    }

    /// Registers an MCP server, `registerMcpServer`.
    ///
    /// Three refusals, all the original's: an invalid configuration, a name another extension already owns,
    /// and a name that differs from a registered one only in `-` versus `_` and would therefore share its
    /// tool namespace.
    ///
    /// # Errors
    ///
    /// `Invalid MCP server registered by extension "<path>": <reason>`,
    /// `MCP server "<name>" is already registered by extension "<owner>"`, or
    /// `MCP server "<name>" conflicts with registered server "<clash>"`.
    pub fn register_mcp_server(&self, name: &str, config: &JsonValue) -> Result<(), String> {
        self.assert_active()?;
        crate::mcp_servers::register_extension_server(
            self.runtime.mcp_servers(),
            name,
            config,
            &self.path,
        )
    }

    /// Removes an MCP server this extension registered, `unregisterMcpServer`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn unregister_mcp_server(&self, name: &str) -> Result<(), String> {
        self.assert_active()?;
        self.runtime.mcp_servers().unregister(name, &self.path);
        Ok(())
    }

    /// Every MCP server the extensions of this runtime registered, `getMcpServers`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn get_mcp_servers(&self) -> Result<Vec<RegisteredMcpServer>, String> {
        self.assert_active()?;
        Ok(self.runtime.mcp_servers().list())
    }

    /// Appends a custom message, `sendMessage`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports, including the runtime not being bound yet.
    pub fn send_message(
        &self,
        message: OutgoingMessage,
        options: SendMessageOptions,
    ) -> Result<(), String> {
        self.assert_active()?;
        self.runtime.actions()?.send_message(message, options);
        Ok(())
    }

    /// Sends a user message, `sendUserMessage`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn send_user_message(
        &self,
        content: MessageContent,
        options: SendUserMessageOptions,
    ) -> Result<(), String> {
        self.assert_active()?;
        self.runtime.actions()?.send_user_message(content, options);
        Ok(())
    }

    /// Appends a custom entry, `appendEntry`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn append_entry(&self, custom_type: &str, data: Option<JsonValue>) -> Result<(), String> {
        self.assert_active()?;
        self.runtime.actions()?.append_entry(custom_type, data);
        Ok(())
    }

    /// Sets the session's display name, `setSessionName`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn set_session_name(&self, name: &str) -> Result<(), String> {
        self.assert_active()?;
        self.runtime.actions()?.set_session_name(name);
        Ok(())
    }

    /// The session's display name, `getSessionName`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn get_session_name(&self) -> Result<Option<String>, String> {
        self.assert_active()?;
        Ok(self.runtime.actions()?.get_session_name())
    }

    /// Sets or clears an entry's label, `setLabel`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn set_label(&self, entry_id: &str, label: Option<&str>) -> Result<(), String> {
        self.assert_active()?;
        self.runtime.actions()?.set_label(entry_id, label);
        Ok(())
    }

    /// The names of the active tools, `getActiveTools`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn get_active_tools(&self) -> Result<Vec<String>, String> {
        self.assert_active()?;
        Ok(self.runtime.actions()?.get_active_tools())
    }

    /// Every configured tool, `getAllTools`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn get_all_tools(&self) -> Result<Vec<ToolInfo>, String> {
        self.assert_active()?;
        Ok(self.runtime.actions()?.get_all_tools())
    }

    /// A copy of the effective settings, `getSettings`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn get_settings(&self) -> Result<Settings, String> {
        self.assert_active()?;
        Ok(self.runtime.actions()?.get_settings())
    }

    /// Replaces the active tool set, `setActiveTools`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn set_active_tools(&self, names: &[String]) -> Result<(), String> {
        self.assert_active()?;
        self.runtime.actions()?.set_active_tools(names);
        Ok(())
    }

    /// Re-reads the tool definitions after a registration, `refreshTools`.
    ///
    /// A no-op before the runner binds, which is the original's `refreshTools: () => {}` and not an oversight:
    /// `registerTool` is valid during loading, and it calls this. Everything a registration changed is
    /// re-read when the runner binds anyway.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn refresh_tools(&self) -> Result<(), String> {
        self.assert_active()?;
        if let Ok(actions) = self.runtime.actions() {
            actions.refresh_tools();
        }
        Ok(())
    }

    /// The slash commands available in this session, `getCommands`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn get_commands(
        &self,
    ) -> Result<Vec<crate::core::slash_commands::SlashCommandInfo>, String> {
        self.assert_active()?;
        Ok(self.runtime.actions()?.get_commands())
    }

    /// Selects the session's model, `setModel`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports, or the session's: the answer is `false` when the
    /// model's provider has no configured authentication.
    pub async fn set_model(&self, model: &Model) -> Result<bool, String> {
        self.assert_active()?;
        let actions = self.runtime.actions().map_err(|error| {
            if error == RUNTIME_NOT_INITIALIZED {
                RUNTIME_NOT_INITIALIZED_PROMISE.to_owned()
            } else {
                error
            }
        })?;
        actions.set_model(model).await
    }

    /// The current thinking level, `getThinkingLevel`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn get_thinking_level(&self) -> Result<ThinkingLevel, String> {
        self.assert_active()?;
        Ok(self.runtime.actions()?.get_thinking_level())
    }

    /// Selects the thinking level, `setThinkingLevel`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn set_thinking_level(&self, level: ThinkingLevel) -> Result<(), String> {
        self.assert_active()?;
        self.runtime.actions()?.set_thinking_level(level);
        Ok(())
    }

    /// Runs a command without a shell, `exec`.
    ///
    /// The original lets `options.cwd` override the API's cwd; [`ExecOptions`] has no `cwd` member, so the
    /// override is a parameter here and the API's cwd is the default.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports, or the spawn refusal.
    pub async fn exec(
        &self,
        command: &str,
        args: &[String],
        cwd: Option<&str>,
        options: &ExecOptions,
    ) -> Result<ExecResult, String> {
        self.assert_active()?;
        let directory = cwd.unwrap_or(&self.cwd);
        exec_command(command, args, Path::new(directory), options)
            .await
            .map_err(|error| error.to_string())
    }

    /// Publishes on the shared event bus, `pi.events.emit`.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn events_emit(&self, channel: &str, data: JsonValue) -> Result<usize, String> {
        self.assert_active()?;
        Ok(self.event_bus.emit(channel, serde_json::Value::from(data)))
    }

    /// Subscribes to the shared event bus, `pi.events.on`.
    ///
    /// The original wraps the handler so a throw is reported as an extension error instead of being printed
    /// with `console.error`, which draws over the interactive TUI. The port's [`EventHandler`] returns a
    /// future with no error channel - a failure is the bus's to report - so there is nothing to wrap; what
    /// remains of the original's behaviour is the tracked handle, which the runtime drops when it is
    /// invalidated and a discarded factory drops immediately.
    ///
    /// # Errors
    ///
    /// The failure [`Self::assert_active`] reports.
    pub fn events_on(
        &self,
        channel: &str,
        handler: EventHandler,
    ) -> Result<TrackedSubscription, String> {
        self.assert_active()?;
        let tracked = self
            .runtime
            .track_event_bus_subscription(self.event_bus.on(channel, handler));
        let mut state = self.lock();
        if state.phase == Phase::Loading {
            state.loading_slots.push(tracked.slot());
        }
        Ok(tracked)
    }

    /// Fails when this extension's API can no longer be used, `assertActive`.
    ///
    /// # Errors
    ///
    /// `Extension "<path>" failed to load and its API is no longer active.` after the factory threw, or the
    /// runtime's staleness message.
    pub fn assert_active(&self) -> Result<(), String> {
        if self.lock().phase == Phase::Failed {
            return Err(format!(
                "Extension \"{}\" failed to load and its API is no longer active.",
                self.path
            ));
        }
        self.runtime.assert_active()
    }

    /// Applies the registrations to `extension`, `commit`.
    ///
    /// The pending flag defaults and runtime changes are applied here and nowhere else: that is what lets a
    /// factory register a provider before a model registry exists, and what makes a factory that throws
    /// register nothing.
    fn commit(&self, extension: &mut LoadedExtension) -> Result<(), String> {
        self.runtime.assert_active()?;
        let (pending_flag_values, pending_changes) = {
            let mut state = self.lock();
            if state.phase != Phase::Loading {
                return Ok(());
            }
            state.phase = Phase::Active;
            state.loading_slots.clear();
            extension.handler_tags = std::mem::take(&mut state.handlers);
            extension.tools = std::mem::take(&mut state.tools);
            extension.commands = std::mem::take(&mut state.commands);
            // `command.sourceInfo = extension.sourceInfo`, the original's `applyExtensionSourceInfo`:
            // a command's provenance is the extension file that registered it.
            for command in &mut extension.commands {
                command.source_info = extension.source_info.clone();
            }
            extension.flags = std::mem::take(&mut state.flags);
            extension.shortcuts = std::mem::take(&mut state.shortcuts);
            extension.message_renderers = std::mem::take(&mut state.message_renderers);
            extension.entry_renderers = std::mem::take(&mut state.entry_renderers);
            if let Some((transformer, surfaces)) = state.markdown_transformer.take() {
                extension.markdown_transformer = Some(transformer);
                extension.markdown_transformer_message_types = surfaces;
            }
            (
                std::mem::take(&mut state.pending_flag_values),
                std::mem::take(&mut state.pending_changes),
            )
        };
        for (name, value) in pending_flag_values {
            if !self.runtime.has_flag(&name) {
                self.runtime.set_flag(&name, value);
            }
        }
        for change in pending_changes {
            self.apply_change(change)?;
        }
        Ok(())
    }

    /// Rejects everything the factory registered, `discard`.
    fn discard(&self) {
        let slots = {
            let mut state = self.lock();
            if state.phase != Phase::Loading {
                return;
            }
            state.phase = Phase::Failed;
            std::mem::take(&mut state.loading_slots)
        };
        for slot in slots {
            self.runtime.release_tracked_subscription(slot);
        }
    }

    /// Queues a runtime change while loading, applies it afterwards.
    fn apply_runtime_change(&self, change: PendingChange) -> Result<(), String> {
        {
            let mut state = self.lock();
            if state.phase == Phase::Loading {
                state.pending_changes.push(change);
                return Ok(());
            }
        }
        self.apply_change(change)
    }

    /// Applies one registry change now.
    fn apply_change(&self, change: PendingChange) -> Result<(), String> {
        match change {
            PendingChange::RegisterProvider { name, config } => {
                self.runtime.register_provider(&name, &config, &self.path)
            }
            PendingChange::RegisterNativeProvider(provider) => {
                self.runtime.register_native_provider(provider, &self.path)
            }
            PendingChange::UnregisterProvider(name) => {
                self.runtime.unregister_provider(&name);
                Ok(())
            }
            PendingChange::RegisterVirtualModel(model) => {
                self.runtime.register_virtual_model(model, &self.path)
            }
            PendingChange::UnregisterVirtualModel { provider, id } => {
                self.runtime.unregister_virtual_model(&provider, &id);
                Ok(())
            }
        }
    }

    /// The API's state. The lock is never held across an `await`.
    fn lock(&self) -> std::sync::MutexGuard<'_, ApiState> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl std::fmt::Debug for ExtensionApi {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExtensionApi")
            .field("path", &self.path)
            .field("cwd", &self.cwd)
            .finish_non_exhaustive()
    }
}

/// What the loader got for one path: a factory it can call, or source for the engine.
///
/// The original has one form - the module jiti imported - because jiti turns both into the same function.
/// The split exists here because a compiled-in extension is a Rust factory and a file on disk is
/// JavaScript, and the loader has to know which it is holding.
#[derive(Clone)]
pub enum ExtensionModule {
    /// A factory this build can call.
    Factory(ExtensionFactory),
    /// JavaScript source, which the QuickJS engine evaluates.
    Scripted(String),
}

impl std::fmt::Debug for ExtensionModule {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExtensionModule::Factory(_) => formatter.write_str("ExtensionModule::Factory"),
            ExtensionModule::Scripted(source) => formatter
                .debug_struct("ExtensionModule::Scripted")
                .field("bytes", &source.len())
                .finish(),
        }
    }
}

/// Where a path's module comes from, `jiti.import`'s place.
///
/// A trait so a test - and any build that ships extensions compiled in - can supply a factory for a path
/// without a file behind it. The default, [`FileModuleLoader`], reads the file.
pub trait ExtensionModuleLoader: Send + Sync {
    /// The module at `resolved_path`, or why it could not be read.
    ///
    /// # Errors
    ///
    /// The read failure, in the text the load error will carry.
    fn load(&self, resolved_path: &Path) -> Result<ExtensionModule, String>;
}

/// The default loader: a file's text, erased of TypeScript when the file is `.ts`, handed to the engine.
///
/// The original compiles a `.ts` file with jiti and imports the result. The port reproduces that by
/// erasing the type-only syntax (`extensions/js/type_erasure.rs`) before the engine sees the text, so a
/// file whose runtime half is JavaScript evaluates the same either way. A construct that cannot be erased
/// without changing behaviour is a load failure naming the construct, not a QuickJS parse error.
#[derive(Debug, Default)]
pub struct FileModuleLoader;

impl ExtensionModuleLoader for FileModuleLoader {
    fn load(&self, resolved_path: &Path) -> Result<ExtensionModule, String> {
        let source = std::fs::read_to_string(resolved_path).map_err(|error| error.to_string())?;
        erase_extension_source(resolved_path, &source)
            .map(ExtensionModule::Scripted)
            .map_err(|error| format!("{}: {error}", resolved_path.display()))
    }
}

/// Everything one load run shares: the cwd, the bus, the runtime and the mode.
#[derive(Clone)]
pub struct LoadContext {
    /// The directory relative paths resolve against.
    pub cwd: String,
    /// The shared event bus, which `pi.events` reaches.
    pub event_bus: SharedEventBus,
    /// The runtime every extension of this run registers into.
    pub runtime: Arc<ExtensionRuntimeState>,
    /// The mode the engine reports to a scripted extension, which `ctx.mode` reads.
    pub mode: ExtensionMode,
}

impl LoadContext {
    /// A context over a fresh runtime and an empty event bus.
    #[must_use]
    pub fn new(cwd: &str, mode: ExtensionMode) -> Self {
        Self {
            cwd: cwd.to_owned(),
            event_bus: Arc::new(crate::event_bus::create_event_bus()),
            runtime: create_extension_runtime(),
            mode,
        }
    }
}

impl std::fmt::Debug for LoadContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LoadContext")
            .field("cwd", &self.cwd)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

/// The module cache and the cwd generation that invalidates it.
///
/// The original caches the compiled factory and clears the whole map when the cwd changes, because the
/// aliases it compiled against resolve relative to it. The port keeps that rule and caches the module
/// rather than a factory: a QuickJS context belongs to one extension, so a factory cannot be shared between
/// two loads, while its source can.
struct ModuleCache {
    cwd: Option<String>,
    generation: u64,
    modules: HashMap<String, ExtensionModule>,
}

fn module_cache() -> &'static Mutex<ModuleCache> {
    static CACHE: OnceLock<Mutex<ModuleCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(ModuleCache {
            cwd: None,
            generation: 0,
            modules: HashMap::new(),
        })
    })
}

/// Drops every cached module, `clearExtensionCache`.
pub fn clear_extension_cache() {
    let mut cache = module_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.modules.clear();
    cache.cwd = None;
    cache.generation += 1;
}

/// One cache token: the resolved cwd and the generation it was made in.
///
/// Public because [`load_extension`] takes one: a caller driving the loop itself keeps the token across the
/// paths of one run, which is what makes the cache a cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheToken {
    cwd: String,
    generation: u64,
}

/// Resolves the cwd and clears the cache when it changed, `useExtensionCacheCwd`.
fn use_cache_cwd(cwd: &str) -> CacheToken {
    let resolved = resolve_path(cwd, cwd, &PathInputOptions::default());
    let mut cache = module_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache
        .cwd
        .as_ref()
        .is_some_and(|existing| *existing != resolved)
    {
        cache.modules.clear();
        cache.generation += 1;
    }
    cache.cwd = Some(resolved.clone());
    CacheToken {
        cwd: resolved,
        generation: cache.generation,
    }
}

/// Whether a token still describes the cache, `isCurrentCacheToken`.
fn is_current_cache_token(token: &CacheToken) -> bool {
    let cache = module_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.cwd.as_ref() == Some(&token.cwd) && cache.generation == token.generation
}

/// Loads one extension from a path, `loadExtension`.
///
/// The returned failure is the text a result records, which is one of the original's two shapes:
/// `Extension does not export a valid factory function: <path>`, or `Failed to load extension: <message>`.
///
/// # Errors
///
/// One of those two texts.
pub async fn load_extension(
    path: &str,
    context: &LoadContext,
    loader: &dyn ExtensionModuleLoader,
    cache: Option<&CacheToken>,
) -> Result<LoadedExtension, String> {
    let resolved = resolve_path(
        path,
        &context.cwd,
        &PathInputOptions {
            normalize_unicode_spaces: true,
            ..PathInputOptions::default()
        },
    );
    let module = load_module(path, Path::new(&resolved), loader, cache)
        .await
        .map_err(|message| format!("Failed to load extension: {message}"))?;
    match module {
        // A scripted module's failure already carries its final shape.
        ExtensionModule::Scripted(source) => load_scripted(path, &resolved, &source, context),
        ExtensionModule::Factory(factory) => {
            initialize_extension(factory, path, &resolved, context)
                .await
                .map_err(|message| format!("Failed to load extension: {message}"))
        }
    }
}

/// Reads the module for `path`, from the cache when the token still holds.
async fn load_module(
    path: &str,
    resolved: &Path,
    loader: &dyn ExtensionModuleLoader,
    cache: Option<&CacheToken>,
) -> Result<ExtensionModule, String> {
    if let Some(token) = cache
        && is_current_cache_token(token)
        && let Some(cached) = module_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .modules
            .get(path)
            .cloned()
    {
        return Ok(cached);
    }
    let module = loader.load(resolved)?;
    if let Some(token) = cache
        && is_current_cache_token(token)
    {
        module_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .modules
            .insert(path.to_owned(), module.clone());
    }
    Ok(module)
}

/// Hands a scripted extension's source to the engine and records what it registered.
///
/// A module with no factory is the original's `Extension does not export a valid factory function`; every
/// other engine failure is a load failure.
fn load_scripted(
    path: &str,
    resolved_path: &str,
    source: &str,
    context: &LoadContext,
) -> Result<LoadedExtension, String> {
    let host = HostBridge::new(context.cwd.clone(), context.mode.as_str());
    // The runtime's MCP registry, so `pi.getMcpServers()` answers it and a registration made by the
    // factory lands where the MCP extension reads live servers.
    host.bind_mcp_servers(Arc::clone(context.runtime.mcp_servers()));
    let engine = match JsExtension::load(extension_name(path), path, source, Arc::clone(&host)) {
        Ok(engine) => engine,
        Err(JsLoadError::NoFactory { .. }) => {
            return Err(format!(
                "Extension does not export a valid factory function: {path}"
            ));
        }
        // The engine's message carries its own framing ("the extension failed to load: the extension factory
        // threw: ...") and the QuickJS stack. The original's `error.message` is the thrown text alone, and
        // nothing here can recover that from a different engine, so the port's text is this prefix plus the
        // engine's message rather than the original's sentence.
        Err(other) => return Err(format!("Failed to load extension: {other}")),
    };
    let mut extension = LoadedExtension::new(
        path,
        resolved_path,
        extension_source_info(path, resolved_path, &context.cwd),
    );
    extension.handler_tags = engine.handler_tags();
    for (kind, name) in engine.registrations() {
        match kind.as_str() {
            "tool" => extension.tools.push(name),
            "command" => {
                let description = host
                    .commands()
                    .into_iter()
                    .find(|command| command.name == name)
                    .map(|command| command.description)
                    .unwrap_or_default();
                extension.commands.push(RegisteredCommand {
                    name,
                    description,
                    source: "extension".to_owned(),
                    source_info: extension.source_info.clone(),
                    handler: unavailable_command(),
                    argument_completions: None,
                });
            }
            "flag" => {
                if let Some(spec) = host.flags().into_iter().find(|flag| flag.name == name) {
                    let flag = scripted_flag(path, &spec);
                    // A scripted extension registers through the same API object as a compiled one, so its
                    // default reaches the runtime's flag table under the same rule: the first declared value
                    // wins.
                    if let Some(value) = flag.default_value()
                        && !context.runtime.has_flag(flag.name())
                    {
                        context.runtime.set_flag(flag.name(), value);
                    }
                    extension.flags.push(flag);
                }
            }
            "shortcut" => {
                if let Some(key) = KeyId::parse(&name) {
                    extension.shortcuts.push(ExtensionShortcut {
                        shortcut: key,
                        description: None,
                        handler: unavailable_shortcut(),
                        extension_path: path.to_owned(),
                    });
                }
            }
            _ => {}
        }
    }
    // `pi.registerMcpServer` calls made by the factory are applied now, into the runtime's registry:
    // the MCP extension reads that registry at `session_start`, which runs after every extension has
    // loaded. A refusal fails the load, which is what the original's throw inside the factory does.
    if let Some((_, message)) = host.apply_mcp_server_requests().into_iter().next() {
        return Err(message);
    }
    Ok(extension)
}

/// Runs one factory and records what it registered, `initializeExtension`.
async fn initialize_extension(
    factory: ExtensionFactory,
    path: &str,
    resolved_path: &str,
    context: &LoadContext,
) -> Result<LoadedExtension, String> {
    let api = ExtensionApi::new(
        path,
        &context.cwd,
        Arc::clone(&context.runtime),
        Arc::clone(&context.event_bus),
    );
    let mut extension = LoadedExtension::new(
        path,
        resolved_path,
        extension_source_info(path, resolved_path, &context.cwd),
    );
    match factory(&api).await {
        Ok(()) => {
            api.commit(&mut extension)?;
            Ok(extension)
        }
        Err(message) => {
            api.discard();
            Err(message)
        }
    }
}

/// The name a scripted extension is reported under: its file stem.
fn extension_name(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("extension")
        .to_owned()
}

/// A scripted extension's flag, rebuilt from what its prelude reported.
fn scripted_flag(path: &str, spec: &FlagSpec) -> ExtensionFlag {
    let default = spec
        .default
        .as_deref()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
    match (spec.kind, default) {
        (crate::extensions::js::api::FlagKind::String, Some(serde_json::Value::String(value))) => {
            ExtensionFlag::String {
                name: spec.name.clone(),
                description: spec.description.clone(),
                default: Some(value),
                extension_path: path.to_owned(),
            }
        }
        // A string flag without a default still takes a value, which is what `--help` shows and what a
        // `--name=value` must match.
        (crate::extensions::js::api::FlagKind::String, _) => ExtensionFlag::String {
            name: spec.name.clone(),
            description: spec.description.clone(),
            default: None,
            extension_path: path.to_owned(),
        },
        (crate::extensions::js::api::FlagKind::Boolean, Some(serde_json::Value::Bool(value))) => {
            ExtensionFlag::Boolean {
                name: spec.name.clone(),
                description: spec.description.clone(),
                default: Some(value),
                extension_path: path.to_owned(),
            }
        }
        (crate::extensions::js::api::FlagKind::Boolean, _) => ExtensionFlag::Boolean {
            name: spec.name.clone(),
            description: spec.description.clone(),
            default: None,
            extension_path: path.to_owned(),
        },
    }
}

/// A command handler for a scripted extension's command.
///
/// The handler body lives in the extension's VM and the engine's dispatch path is event-shaped, so invoking
/// a command from Rust is not implemented. Answering with an error is the choice
/// `core::extensions::runtime_binding` already makes, and it is visible rather than silent.
fn unavailable_command() -> CommandHandler {
    Arc::new(|_args: String, _host: &dyn ExtensionHost| {
        Box::pin(async {
            Err("extension commands cannot be invoked by the scripted runtime".to_owned())
        }) as CommandFuture
    })
}

/// A shortcut handler for a scripted extension's shortcut, for the reason [`unavailable_command`] gives.
fn unavailable_shortcut() -> ShortcutHandler {
    Arc::new(|_host: &dyn ExtensionHost| {
        Box::pin(async {
            Err("extension shortcuts cannot be invoked by the scripted runtime".to_owned())
        }) as ShortcutFuture
    })
}

/// Where an extension came from, `createExtension`'s synthetic source info.
///
/// `createExtension` answers `local` for every real path and the original then overwrites it with the
/// package manager's record (`applyExtensionSourceInfo`); this crate's resource loader does the same.
/// A path inside a package's install directory is answered as that package here as well, so a caller
/// that reads a loaded extension before the registry is applied - the binding evaluates extensions
/// from their paths - still sees the package rather than `local`.
fn extension_source_info(path: &str, resolved_path: &str, cwd: &str) -> SourceInfo {
    if let Some(installed) = crate::core::source_info::installed_package_source_info(
        path,
        &crate::config::get_agent_dir(&crate::config::PackageInfo::defaults()),
        cwd,
    ) {
        return installed;
    }
    // `source` distinguishes a settings entry ("local") from a file the default directories were
    // scanned for ("auto"). This loader is handed paths, not metadata, so the rule is the original's
    // directory rule: a path under `<agentDir>/extensions` or `<cwd>/.pi/extensions` is auto-discovered.
    let normalized = crate::utils::paths::normalize_path(
        resolved_path,
        &crate::utils::paths::PathInputOptions::default(),
    );
    let auto = [
        format!(
            "{}/extensions",
            crate::config::get_agent_dir(&crate::config::PackageInfo::defaults())
        ),
        format!(
            "{}/{}/extensions",
            cwd,
            crate::config::DEFAULT_CONFIG_DIR_NAME
        ),
    ]
    .iter()
    .any(|root| {
        let root = crate::utils::paths::normalize_path(
            root,
            &crate::utils::paths::PathInputOptions::default(),
        );
        normalized == root
            || crate::utils::paths::is_path_within(
                &root,
                &normalized,
                crate::utils::paths::host_path_platform(),
            )
    });
    let source = get_synthetic_path_source(path).unwrap_or_else(|| {
        if auto {
            "auto".to_owned()
        } else {
            "local".to_owned()
        }
    });
    let base_dir = if is_synthetic_path(path) {
        None
    } else {
        Path::new(resolved_path)
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned())
    };
    let mut options = SyntheticSourceInfoOptions::new(&source);
    options.base_dir = base_dir;
    create_synthetic_source_info(path, &options)
}

/// Loads extensions from paths, `loadExtensions`.
///
/// One extension's failure is an error against its path and does not stop the others, which is the whole of
/// the original's error isolation.
pub async fn load_extensions(
    paths: &[String],
    context: &LoadContext,
    loader: &dyn ExtensionModuleLoader,
) -> LoadExtensionsResult {
    load_extensions_internal(paths, context, loader, None).await
}

/// Loads extensions from paths, keeping modules cached per cwd, `loadExtensionsCached`.
pub async fn load_extensions_cached(
    paths: &[String],
    context: &LoadContext,
    loader: &dyn ExtensionModuleLoader,
) -> LoadExtensionsResult {
    let token = use_cache_cwd(&context.cwd);
    load_extensions_internal(paths, context, loader, Some(token)).await
}

/// The shared body of the three load entry points.
async fn load_extensions_internal(
    paths: &[String],
    context: &LoadContext,
    loader: &dyn ExtensionModuleLoader,
    cache: Option<CacheToken>,
) -> LoadExtensionsResult {
    let mut extensions = Vec::new();
    let mut errors = Vec::new();
    for path in paths {
        match load_extension(path, context, loader, cache.as_ref()).await {
            Ok(extension) => extensions.push(extension),
            Err(message) => errors.push(ExtensionLoadError {
                path: path.clone(),
                error: message,
            }),
        }
    }
    LoadExtensionsResult {
        extensions,
        errors,
        warnings: Vec::<ExtensionLoadWarning>::new(),
        runtime: Arc::clone(&context.runtime),
    }
}

/// Creates an extension from an inline factory, `loadExtensionFromFactory`.
///
/// # Errors
///
/// The factory's failure, unprefixed: the original's inline path records `error.message` alone, which is why
/// this does not add `Failed to load extension:`.
pub async fn load_extension_from_factory(
    factory: ExtensionFactory,
    context: &LoadContext,
    path: &str,
) -> Result<LoadedExtension, String> {
    initialize_extension(factory, path, path, context).await
}

/// Loads a list of inline extensions, `loadExtensionFactories`.
///
/// Each one's path is its name or its position, and `hidden`/`replaceable` are the declaration's, which is
/// what a caller reads to decide which built-ins a user extension replaced.
pub async fn load_extension_factories(
    inline: &[InlineExtension],
    context: &LoadContext,
) -> LoadExtensionsResult {
    let mut extensions = Vec::new();
    let mut errors = Vec::new();
    for (index, candidate) in inline.iter().enumerate() {
        let path = candidate.path(index);
        match load_extension_from_factory(Arc::clone(candidate.factory()), context, &path).await {
            Ok(mut extension) => {
                extension.hidden = candidate.hidden();
                extension.replaceable = candidate.replaceable();
                extensions.push(extension);
            }
            Err(message) => errors.push(ExtensionLoadError {
                path,
                error: message,
            }),
        }
    }
    LoadExtensionsResult {
        extensions,
        errors,
        warnings: Vec::new(),
        runtime: Arc::clone(&context.runtime),
    }
}

/// Discovers and loads extensions from the standard locations, `discoverAndLoadExtensions`.
///
/// The order is the original's, and it is a precedence rule: `<cwd>/.pi/extensions` first, then
/// `<agent_dir>/extensions`, then the configured paths, de-duplicated by the path each entry resolves to. A
/// configured path that is a directory contributes its manifest's entries or its index, and only when it
/// has neither does it contribute the files it holds - the original's `resolveExtensionEntries`-then-
/// `discoverExtensionsInDir` order.
pub async fn discover_and_load_extensions(
    configured_paths: &[String],
    cwd: &str,
    agent_dir: &str,
    event_bus: SharedEventBus,
    loader: &dyn ExtensionModuleLoader,
) -> LoadExtensionsResult {
    let resolved_cwd = resolve_path(cwd, cwd, &PathInputOptions::default());
    let resolved_agent_dir = resolve_path(agent_dir, agent_dir, &PathInputOptions::default());
    let context = LoadContext {
        cwd: resolved_cwd.clone(),
        event_bus,
        runtime: create_extension_runtime(),
        mode: ExtensionMode::Print,
    };
    // The configured paths are resolved against the cwd before discovery sees them, which is
    // `discoverAndLoadExtensions`'s `resolvePath(p, resolvedCwd)` and what makes the seen-set in
    // `registry::discover` de-duplicate a relative path against the absolute one it reaches.
    let configured: Vec<PathBuf> = configured_paths
        .iter()
        .map(|configured| {
            PathBuf::from(resolve_path(
                configured,
                &resolved_cwd,
                &PathInputOptions {
                    normalize_unicode_spaces: true,
                    ..PathInputOptions::default()
                },
            ))
        })
        .collect();
    let discovered = crate::extensions::js::registry::discover(
        Path::new(&resolved_cwd),
        Path::new(&resolved_agent_dir),
        &configured,
    );
    let paths: Vec<String> = discovered
        .into_iter()
        .map(|found| found.path.to_string_lossy().into_owned())
        .collect();
    load_extensions(&paths, &context, loader).await
}
