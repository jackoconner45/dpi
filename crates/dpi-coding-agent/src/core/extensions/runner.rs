// The extension runner: the merge rules around the handlers, ported from `core/extensions/runner.ts`.
//
// dpi's `ExtensionRunner` does more than dispatch: it owns commands, tools, UI, MCP servers and the
// session. Those halves land with the session and the JS registry. What belongs here is the part that
// decides what a handler's answer means: which events thread their running state, which take the
// first decision, which accumulate, and which let the last handler win.
//
// The engine's `Extension::on_event_at` drives one handler at a time, which is what lets the runner
// rebuild an event between handlers exactly as dpi does.

use std::collections::HashMap;
use std::sync::Arc;

use dpi_agent::AgentMessage;
use dpi_ai_core::{ImageContent, JsonValue};
use serde_json::Value as Json;

use crate::core::agent_session::extensions::{
    BoundaryContextPreview, ExtensionMessage, InputDecision, OfferedPath,
    ResourcePaths as OfferedResourcePaths, SessionBoundaryDraft,
};
use crate::core::system_prompt::{
    BuildSystemPromptOptions, NormalizedBuildSystemPromptOptions, build_system_prompt,
    normalize_build_system_prompt_options,
};
use crate::extensions::js::api::HostBridge;
use crate::extensions::js::engine::JsLoadError;
use crate::extensions::js::registry::ScriptedExtensions;
use crate::extensions::{
    AgentStartKind, DiscoverReason, Extension, ExtensionError, ExtensionEvent, ExtensionHost,
    ExtensionMode, ExtensionReply, InputSource, ToolResultEdit, TrustAnswer,
};

/// The host a scripted extension sees while the runner dispatches.
struct RunnerHost {
    cwd: String,
    mode: ExtensionMode,
    idle: bool,
    project_trusted: bool,
    session_id: Option<String>,
    session_file: Option<String>,
    model: Option<(String, String)>,
}

impl ExtensionHost for RunnerHost {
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

/// What started a `before_agent_start` dispatch.
pub enum BeforeAgentStartTrigger {
    /// A user prompt, after expansion.
    User {
        /// The prompt text.
        prompt: String,
        /// Attached images.
        images: Vec<ImageContent>,
    },
    /// A custom message from another extension.
    Custom {
        /// The message as JSON.
        message: JsonValue,
    },
}

/// Every `before_agent_start` contribution, plus the prompt options after the last handler.
pub struct BeforeAgentStartOutcome {
    /// The messages handlers asked to append, in handler order.
    pub messages: Vec<ExtensionMessage>,
    /// The prompt options, including the last forced prompt.
    pub options: NormalizedBuildSystemPromptOptions,
}

/// The result of a boundary dispatch, `BoundaryDispatchResult`.
pub struct BoundaryDispatchResult {
    /// The drafts that survived, or none when a preview failed.
    pub entries: Vec<SessionBoundaryDraft>,
    /// Whether a handler asked for one more request.
    pub continue_run: bool,
    /// The preview rebuilt after the last handler.
    pub context: BoundaryContextPreview,
    /// Whether every preview could be built.
    pub valid: bool,
}

/// A command name as the user types it, with dpi's duplicate-name suffix.
///
/// `owner` is `RegisteredCommand.sourceInfo`'s path: the resolved list keeps the extension each
/// command came from, so a host can attribute it and a caller can invoke the right one when two
/// extensions registered the same name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedCommand {
    /// The bare name the extension registered.
    pub name: String,
    /// The name with a suffix when the bare name was registered more than once.
    pub invocation_name: String,
    /// The one-line description.
    pub description: String,
    /// The path of the extension that registered it.
    pub owner: String,
}

/// The runner over a set of loaded extensions.
pub struct ExtensionRunner {
    extensions: ScriptedExtensions,
    bridge: Arc<HostBridge>,
    cwd: String,
    errors: Vec<ExtensionError>,
    /// What the host is reporting, copied from the dispatcher before each event.
    ///
    /// The runner builds its own [`RunnerHost`] for the dispatch it drives internally (the
    /// per-extension `emit_one` path and the tool/command calls), and that host is refreshed onto the
    /// bridge after the caller's own refresh. Copying the caller's answers here is what keeps the
    /// second refresh from blanking what the first one wrote - without it `ctx.model` and
    /// `ctx.sessionManager` were empty inside every handler, because the runner's host answered
    /// `None` for both.
    host: HostState,
}

/// The host facts a runner carries between dispatches.
struct HostState {
    mode: ExtensionMode,
    idle: bool,
    project_trusted: bool,
    session_id: Option<String>,
    session_file: Option<String>,
    model: Option<(String, String)>,
}

impl Default for HostState {
    fn default() -> Self {
        Self {
            mode: ExtensionMode::Print,
            idle: true,
            project_trusted: false,
            session_id: None,
            session_file: None,
            model: None,
        }
    }
}

impl ExtensionRunner {
    /// An empty runner reporting `cwd` to its contexts.
    #[must_use]
    pub fn new(cwd: impl Into<String>) -> Self {
        let cwd = cwd.into();
        let bridge = HostBridge::new(cwd.clone(), "print");
        Self {
            extensions: ScriptedExtensions::new(Arc::clone(&bridge)),
            bridge,
            cwd,
            errors: Vec::new(),
            host: HostState::default(),
        }
    }

    /// Copies the dispatcher's answers onto the host this runner hands its own dispatch.
    ///
    /// Called by the caller before each event, next to the bridge refresh: the runner dispatches
    /// internally through [`RunnerHost`], so the facts have to travel with the runner rather than only
    /// onto the bridge.
    pub fn apply_host(&mut self, host: &dyn crate::extensions::ExtensionHost) {
        self.host.mode = host.mode();
        self.host.idle = host.is_idle();
        self.host.project_trusted = host.is_project_trusted();
        self.host.session_id = host.session_id().map(str::to_owned);
        self.host.session_file = host.session_file().map(str::to_owned);
        self.host.model = host
            .model()
            .map(|(provider, model)| (provider.to_owned(), model.to_owned()));
    }

    /// Loads a JavaScript extension from `source`.
    ///
    /// # Errors
    ///
    /// [`JsLoadError`] from the engine, in which case nothing is registered.
    pub fn add_scripted(
        &mut self,
        name: impl Into<String>,
        path: impl Into<String>,
        source: &str,
    ) -> Result<(), JsLoadError> {
        self.extensions.add_scripted(name, path, source)
    }

    /// Adds a compiled extension.
    pub fn add(&mut self, extension: Box<dyn Extension>) {
        self.extensions.add(extension);
    }

    /// The names two extensions both registered, as `(offending path, message)`.
    ///
    /// `resource-loader.ts`'s `detectExtensionConflicts`: tools and flags are single-owner names, so
    /// the second registration is reported against the extension that made it, naming the first as
    /// the owner. Commands are deliberately not checked - a duplicate command is what the command
    /// resolver's load order exists for - and every extension stays loaded, because the original
    /// reports the conflict and keeps going (`addExtensionConflictDiagnostics`). What makes startup
    /// abort is the *error diagnostic* a conflict becomes, not a rejection of the extension.
    ///
    /// The bridge records every registration with the extension path that made it, in load order,
    /// which is the same list the original walks.
    #[must_use]
    pub fn registration_conflicts(&self) -> Vec<(String, String)> {
        let mut conflicts = Vec::new();
        let mut tool_owners: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        for tool in self.bridge.tools() {
            match tool_owners.get(&tool.name) {
                Some(owner) if *owner != tool.owner => conflicts.push((
                    tool.owner.clone(),
                    format!("Tool \"{}\" conflicts with {owner}", tool.name),
                )),
                Some(_) => {}
                None => {
                    tool_owners.insert(tool.name.clone(), tool.owner.clone());
                }
            }
        }
        let mut flag_owners: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        for flag in self.bridge.flags() {
            match flag_owners.get(&flag.name) {
                Some(owner) if *owner != flag.owner => conflicts.push((
                    flag.owner.clone(),
                    format!("Flag \"--{}\" conflicts with {owner}", flag.name),
                )),
                Some(_) => {}
                None => {
                    flag_owners.insert(flag.name.clone(), flag.owner.clone());
                }
            }
        }
        conflicts
    }

    /// The failures handlers reported, in dispatch order.
    #[must_use]
    pub fn errors(&self) -> &[ExtensionError] {
        &self.errors
    }

    /// Forgets reported failures, for a runner reused across independent scenarios.
    pub fn clear_errors(&mut self) {
        self.errors.clear();
    }

    /// Whether any extension has a handler for `tag`.
    #[must_use]
    pub fn has_handlers(&self, tag: &str) -> bool {
        self.extensions
            .extensions()
            .iter()
            .any(|extension| extension.handler_count(tag) > 0)
    }

    /// The commands extensions registered, with unique invocation names.
    #[must_use]
    pub fn registered_commands(&self) -> Vec<ResolvedCommand> {
        resolve_commands(&self.bridge.commands())
    }

    /// The bridge every scripted extension of this runner reports its registrations to.
    ///
    /// The registration table only grows, so a caller may read it without the runner: that is what
    /// lets a `&self` question (the session's `registered_tools`, `commands`, `flag_values`) answer
    /// while a dispatch is in flight, which the runner's own `&mut self` methods cannot.
    #[must_use]
    pub fn bridge(&self) -> &Arc<HostBridge> {
        &self.bridge
    }

    /// Calls a tool the extension at `owner` registered, `JsExtension::call_tool`'s session path.
    ///
    /// # Errors
    ///
    /// The extension's own failure: an unknown name, a thrown `execute`, or a dead thread. The
    /// caller turns it into a tool failure, which is how the original reports a rejected `execute`.
    pub async fn call_tool(
        &mut self,
        owner: &str,
        tool: &str,
        parameters: &JsonValue,
    ) -> Result<JsonValue, ExtensionError> {
        let host = self.host();
        self.bridge.refresh(&host);
        for extension in self.extensions.extensions_mut() {
            if extension.path() != owner {
                continue;
            }
            return match extension.call_tool(tool, parameters).await {
                Some(result) => result,
                None => Err(ExtensionError::new(
                    owner,
                    tool,
                    "the extension cannot be called for its tools",
                )),
            };
        }
        Err(ExtensionError::new(
            owner,
            tool,
            "the extension that registered the tool is not loaded",
        ))
    }

    /// Runs a command the extension at `owner` registered, reporting what a user sees as the answer.
    ///
    /// # Errors
    ///
    /// The handler's failure, or the reason no handler could be reached. The original reports a
    /// throwing command handler and carries on; the host that invoked it here does the same with the
    /// message this returns.
    pub async fn call_command(
        &mut self,
        owner: &str,
        name: &str,
        args: &str,
        host: &dyn ExtensionHost,
    ) -> Result<(), String> {
        // The command context is the dispatching host's, exactly as for an event: `ctx.cwd`,
        // `ctx.mode` and `ctx.ui.notify` must report the session the user typed the command in.
        self.bridge.refresh(host);
        for extension in self.extensions.extensions_mut() {
            if extension.path() != owner {
                continue;
            }
            return match extension.call_command(name, args).await {
                Some(Ok(_)) => Ok(()),
                Some(Err(error)) => Err(error.message),
                None => Err("the extension cannot be called for its commands".to_owned()),
            };
        }
        Err(format!(
            "the extension that registered `/{name}` is not loaded"
        ))
    }

    /// Runs the renderer registered for `name` in `kind` (`"message"`, `"entry"` or `"tool"`).
    ///
    /// The renderer is a closure inside the owning extension's VM, so the row is asked for over the
    /// same channel its tools and commands use. `None` means no extension owns that name, or the one
    /// that does answered "no opinion" - both draw the default row.
    pub fn render_ui(
        &mut self,
        kind: &str,
        name: &str,
        payload: &JsonValue,
        options: &JsonValue,
    ) -> Option<JsonValue> {
        let extensions = self.extensions.extensions_mut();
        for extension in extensions {
            if !extension
                .renderer_types(kind)
                .iter()
                .any(|owned| owned == name)
            {
                continue;
            }
            return extension
                .render_ui(kind, name, payload, options)
                .ok()
                .flatten();
        }
        None
    }

    /// Delivers one key sequence to the extension that installed a custom component of `kind`.
    ///
    /// Only the extension that called `setFooter`/`setHeader`/`setEditorComponent` has a component to
    /// draw, so the first extension that answers owns the keystroke. `None` is "no custom component":
    /// the built-in editor handles it, which is what the original's `editorComponentFactory` being
    /// unset means.
    pub fn input_ui(&mut self, kind: &str, input: &str) -> Option<JsonValue> {
        let extensions = self.extensions.extensions_mut();
        for extension in extensions {
            if let Ok(Some(answer)) = extension.input_ui(kind, input) {
                return Some(answer);
            }
        }
        None
    }

    /// Dispatches an observing event, keeping the last answer and stopping on the first cancellation.
    pub async fn emit(&mut self, event: &ExtensionEvent) -> Option<ExtensionReply> {
        let host = self.host();
        self.bridge.refresh(&host);
        let result = self.emit_through_extensions(event, &host).await;
        // A handler may have registered an MCP server (`dpi.registerMcpServer`). Its config sits in the
        // bridge's queue until an owner applies it; doing that here is what makes a registration made
        // mid-session connect: the registry's change listener then emits `mcp_servers_change`, which
        // is the hook the built-in MCP extension connects servers on.
        self.bridge.apply_mcp_server_requests();
        result
    }

    async fn emit_through_extensions(
        &mut self,
        event: &ExtensionEvent,
        host: &dyn crate::extensions::ExtensionHost,
    ) -> Option<ExtensionReply> {
        let cancellable = matches!(
            event,
            ExtensionEvent::SessionBeforeSwitch { .. }
                | ExtensionEvent::SessionBeforeFork { .. }
                | ExtensionEvent::SessionBeforeCompact { .. }
                | ExtensionEvent::SessionBeforeTree { .. }
        );
        let mut result = None;
        let errors = &mut self.errors;
        for extension in self.extensions.extensions_mut().iter_mut() {
            for index in 0.. {
                let Some(answer) = extension.on_event_at(event, host, index).await else {
                    break;
                };
                match answer {
                    Ok(reply) if !matches!(reply, ExtensionReply::None) => {
                        let cancel = matches!(reply, ExtensionReply::Cancel { .. });
                        result = Some(reply);
                        if cancellable && cancel {
                            return result;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => errors.push(error),
                }
            }
        }
        result
    }

    /// The cache warmer's action unless a handler overrides it; the last override wins.
    pub async fn emit_cache_warming_decision(&mut self, action: &str) -> String {
        let host = self.host();
        self.bridge.refresh(&host);
        let mut current = action.to_owned();
        let errors = &mut self.errors;
        for extension in self.extensions.extensions_mut().iter_mut() {
            for index in 0.. {
                let event = ExtensionEvent::CacheWarmingDecision {
                    decision: Json::String(current.clone()).into(),
                };
                let Some(answer) = extension.on_event_at(&event, &host, index).await else {
                    break;
                };
                match answer {
                    Ok(ExtensionReply::CacheWarming { action }) => current = action,
                    Ok(_) => {}
                    Err(error) => errors.push(error),
                }
            }
        }
        current
    }

    /// Threads the message through `message_end` handlers and returns a replacement only if one changed it.
    pub async fn emit_message_end(&mut self, event: ExtensionEvent) -> Option<AgentMessage> {
        let ExtensionEvent::MessageEnd { mut message } = event else {
            unreachable!("emit_message_end takes a message_end event");
        };
        let tag = "message_end";
        let host = self.host();
        self.bridge.refresh(&host);
        let mut modified = false;
        let errors = &mut self.errors;
        for extension in self.extensions.extensions_mut().iter_mut() {
            let path = extension.path().to_owned();
            for index in 0.. {
                let current = ExtensionEvent::MessageEnd {
                    message: message.clone(),
                };
                let Some(answer) = extension.on_event_at(&current, &host, index).await else {
                    break;
                };
                match answer {
                    Ok(ExtensionReply::Message(replacement)) => {
                        if replacement.role() != message.role() {
                            errors.push(ExtensionError::new(
                                path.clone(),
                                tag,
                                "message_end handlers must return a message with the same role",
                            ));
                        } else {
                            message = replacement;
                            modified = true;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => errors.push(error),
                }
            }
        }
        modified.then_some(message)
    }

    /// Merges partial `tool_result` answers member by member into the running result.
    pub async fn emit_tool_result(&mut self, event: ExtensionEvent) -> Option<ToolResultEdit> {
        let ExtensionEvent::ToolResult {
            tool_name,
            tool_call_id,
            parent_tool_call_id,
            input,
            mut content,
            mut structured_content,
            mut is_error,
            mut usage,
            mut details,
        } = event
        else {
            unreachable!("emit_tool_result takes a tool_result event");
        };
        let host = self.host();
        self.bridge.refresh(&host);
        let mut modified = false;
        let errors = &mut self.errors;
        for extension in self.extensions.extensions_mut().iter_mut() {
            for index in 0.. {
                let current = ExtensionEvent::ToolResult {
                    tool_name: tool_name.clone(),
                    tool_call_id: tool_call_id.clone(),
                    parent_tool_call_id: parent_tool_call_id.clone(),
                    input: input.clone(),
                    content: content.clone(),
                    structured_content: structured_content.clone(),
                    is_error,
                    usage: usage.clone(),
                    details: details.clone(),
                };
                let Some(answer) = extension.on_event_at(&current, &host, index).await else {
                    break;
                };
                if let Ok(ExtensionReply::ToolResult(edit)) = answer {
                    if let Some(replacement) = edit.content {
                        content = replacement;
                        // Structured content that was not replaced no longer matches the content.
                        if edit.structured_content.is_none() {
                            structured_content = None;
                        }
                        modified = true;
                    }
                    if let Some(replacement) = edit.details {
                        details = Some(replacement);
                        modified = true;
                    }
                    if let Some(replacement) = edit.structured_content {
                        structured_content = Some(replacement);
                        modified = true;
                    }
                    if let Some(replacement) = edit.is_error {
                        is_error = replacement;
                        modified = true;
                    }
                    if let Some(replacement) = edit.usage {
                        usage = Some(replacement);
                        modified = true;
                    }
                } else if let Err(error) = answer {
                    errors.push(error);
                }
            }
        }
        modified.then_some(ToolResultEdit {
            content: Some(content),
            details,
            structured_content,
            is_error: Some(is_error),
            usage,
        })
    }

    /// The first `tool_call` block wins; a handler's failure propagates rather than being reported.
    pub async fn emit_tool_call(
        &mut self,
        event: &ExtensionEvent,
    ) -> Result<Option<ExtensionReply>, ExtensionError> {
        let host = self.host();
        self.bridge.refresh(&host);
        let mut result = None;
        for extension in self.extensions.extensions_mut().iter_mut() {
            for index in 0.. {
                let Some(answer) = extension.on_event_at(event, &host, index).await else {
                    break;
                };
                let reply = answer?;
                if let ExtensionReply::Block(_) = &reply {
                    return Ok(Some(reply));
                }
                if !matches!(reply, ExtensionReply::None) {
                    result = Some(reply);
                }
            }
        }
        Ok(result)
    }

    /// The first valid `user_bash` result wins, like a veto on local execution.
    pub async fn emit_user_bash(&mut self, event: &ExtensionEvent) -> Option<JsonValue> {
        let host = self.host();
        self.bridge.refresh(&host);
        let errors = &mut self.errors;
        for extension in self.extensions.extensions_mut().iter_mut() {
            for index in 0.. {
                let Some(answer) = extension.on_event_at(event, &host, index).await else {
                    break;
                };
                match answer {
                    Ok(ExtensionReply::UserBash(result)) => return Some(result),
                    Ok(_) => {}
                    Err(error) => errors.push(error),
                }
            }
        }
        None
    }

    /// Runs `context` handlers without the system prompt, then `context_with_system` handlers with it.
    pub async fn emit_context(&mut self, messages: Vec<AgentMessage>) -> Vec<AgentMessage> {
        let host = self.host();
        self.bridge.refresh(&host);
        let mut current = messages;
        let errors = &mut self.errors;
        for tag in ["context", "context_with_system"] {
            for extension in self.extensions.extensions_mut().iter_mut() {
                let path = extension.path().to_owned();
                for index in 0.. {
                    let event = if tag == "context" {
                        ExtensionEvent::Context {
                            messages: current
                                .iter()
                                .filter(|message| message.role() != "system")
                                .cloned()
                                .collect(),
                        }
                    } else {
                        ExtensionEvent::ContextWithSystem {
                            messages: current.clone(),
                        }
                    };
                    let Some(answer) = extension.on_event_at(&event, &host, index).await else {
                        break;
                    };
                    match answer {
                        Ok(ExtensionReply::Messages(returned)) => {
                            if tag == "context" {
                                let visible: Vec<AgentMessage> = current
                                    .iter()
                                    .filter(|message| message.role() != "system")
                                    .cloned()
                                    .collect();
                                // dpi compares by identity; a JSON reply cannot carry identity, so an
                                // equal list is the closest answer and keeps the system messages.
                                if returned != visible {
                                    current = replay_system_message(&current, returned);
                                }
                            } else {
                                let had_leading_system = current
                                    .first()
                                    .is_some_and(|message| message.role() == "system");
                                current = returned;
                                if had_leading_system
                                    && !current
                                        .first()
                                        .is_some_and(|message| message.role() == "system")
                                {
                                    errors.push(ExtensionError::new(
                                        path.clone(),
                                        tag,
                                        "Handler removed the leading system message; the request has no prompt or initial tool declarations. Keep it at index 0 or replace a dropped prefix with getCurrentSystemMessage().",
                                    ));
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(error) => errors.push(error),
                    }
                }
            }
        }
        current
    }

    /// The last non-undefined payload replaces the request, starting from the caller's payload.
    pub async fn emit_before_provider_request(&mut self, payload: JsonValue) -> JsonValue {
        let host = self.host();
        self.bridge.refresh(&host);
        let mut current = payload;
        let errors = &mut self.errors;
        for extension in self.extensions.extensions_mut().iter_mut() {
            for index in 0.. {
                let event = ExtensionEvent::BeforeProviderRequest {
                    payload: current.clone(),
                };
                let Some(answer) = extension.on_event_at(&event, &host, index).await else {
                    break;
                };
                match answer {
                    Ok(ExtensionReply::Payload(replacement)) => current = replacement,
                    Ok(_) => {}
                    Err(error) => errors.push(error),
                }
            }
        }
        current
    }

    /// Header handlers mutate the headers in place; their return values are ignored.
    pub async fn emit_before_provider_headers(&mut self, headers: JsonValue) -> JsonValue {
        let host = self.host();
        self.bridge.refresh(&host);
        let event = ExtensionEvent::BeforeProviderHeaders {
            headers: headers.clone(),
        };
        let errors = &mut self.errors;
        for extension in self.extensions.extensions_mut().iter_mut() {
            for index in 0.. {
                let Some(answer) = extension.on_event_at(&event, &host, index).await else {
                    break;
                };
                if let Err(error) = answer {
                    errors.push(error);
                }
            }
        }
        headers
    }

    /// Collects every `before_agent_start` message and chains each forced prompt to the next handler.
    pub async fn emit_before_agent_start(
        &mut self,
        trigger: BeforeAgentStartTrigger,
        options: &BuildSystemPromptOptions,
    ) -> BeforeAgentStartOutcome {
        let host = self.host();
        self.bridge.refresh(&host);
        let mut options = normalize_build_system_prompt_options(options);
        let mut messages = Vec::new();
        let errors = &mut self.errors;
        for extension in self.extensions.extensions_mut().iter_mut() {
            for index in 0.. {
                let event = ExtensionEvent::BeforeAgentStart {
                    kind: match &trigger {
                        BeforeAgentStartTrigger::User { .. } => AgentStartKind::User,
                        BeforeAgentStartTrigger::Custom { .. } => AgentStartKind::Custom,
                    },
                    system_prompt: render_prompt(&options),
                    system_prompt_options: prompt_options_json(&options),
                    prompt: match &trigger {
                        BeforeAgentStartTrigger::User { prompt, .. } => Some(prompt.clone()),
                        BeforeAgentStartTrigger::Custom { .. } => None,
                    },
                    images: match &trigger {
                        BeforeAgentStartTrigger::User { images, .. } => images.clone(),
                        BeforeAgentStartTrigger::Custom { .. } => Vec::new(),
                    },
                    message: match &trigger {
                        BeforeAgentStartTrigger::User { .. } => None,
                        BeforeAgentStartTrigger::Custom { message } => Some(message.clone()),
                    },
                };
                let Some(answer) = extension.on_event_at(&event, &host, index).await else {
                    break;
                };
                match answer {
                    Ok(ExtensionReply::BeforeAgentStart(contribution)) => {
                        if let Some(message) = contribution.message {
                            messages.push(message);
                        }
                        if let Some(prompt) = contribution.system_prompt {
                            options.force_system_prompt = Some(prompt);
                        }
                        // The handler edited `systemPromptOptions` in place, which the original sees
                        // because it is one object; the port has to take the edited shape back.
                        if let Some(edited) = contribution.system_prompt_options {
                            if let Some(sections) = edited.get("sections").and_then(Json::as_object)
                            {
                                for (name, value) in sections.iter() {
                                    let Some(value) = value.as_str() else {
                                        continue;
                                    };
                                    options.sections.insert(name.to_owned(), value.to_owned());
                                }
                            }
                            if let Some(tools) = edited
                                .get("selectedTools")
                                .and_then(Json::as_array)
                                .map(|tools| {
                                    tools
                                        .iter()
                                        .filter_map(Json::as_str)
                                        .map(str::to_owned)
                                        .collect::<Vec<_>>()
                                })
                            {
                                options.selected_tools = tools;
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(error) => errors.push(error),
                }
            }
        }
        BeforeAgentStartOutcome { messages, options }
    }

    /// Accumulates every path an extension offers, attributed to the extension that offered it.
    pub async fn emit_resources_discover(
        &mut self,
        cwd: &str,
        reason: DiscoverReason,
    ) -> OfferedResourcePaths {
        let host = self.host();
        self.bridge.refresh(&host);
        let event = ExtensionEvent::ResourcesDiscover {
            cwd: cwd.to_owned(),
            reason,
        };
        let mut offered = OfferedResourcePaths::default();
        let errors = &mut self.errors;
        for extension in self.extensions.extensions_mut().iter_mut() {
            let path = extension.path().to_owned();
            for index in 0.. {
                let Some(answer) = extension.on_event_at(&event, &host, index).await else {
                    break;
                };
                if let Ok(ExtensionReply::Resources(paths)) = answer {
                    push_paths(&mut offered.skill_paths, paths.skill_paths, &path);
                    push_paths(&mut offered.prompt_paths, paths.prompt_paths, &path);
                    push_paths(&mut offered.theme_paths, paths.theme_paths, &path);
                } else if let Err(error) = answer {
                    errors.push(error);
                }
            }
        }
        offered
    }

    /// Runs a boundary event, rebuilding the preview after every handler.
    ///
    /// # Errors
    ///
    /// The first preview the caller cannot build is the caller's failure and propagates; later ones
    /// are reported as invalid boundary entries and discard the drafts.
    pub async fn emit_boundary<F>(
        &mut self,
        event: &ExtensionEvent,
        build: F,
    ) -> Result<BoundaryDispatchResult, String>
    where
        F: FnMut(&[SessionBoundaryDraft]) -> Result<BoundaryContextPreview, String>,
    {
        let host = self.host();
        self.bridge.refresh(&host);
        let mut build = build;
        let mut entries: Vec<SessionBoundaryDraft> = Vec::new();
        let mut continue_run = false;
        let mut context = build(&entries)?;
        let mut valid = true;
        let errors = &mut self.errors;
        for extension in self.extensions.extensions_mut().iter_mut() {
            let path = extension.path().to_owned();
            let tag = event.tag();
            for index in 0.. {
                self.bridge.set_boundary(
                    serde_json::json!({
                        "entries": drafts_json(&entries),
                        "continue": continue_run,
                        "context": { "canContinue": context.can_continue },
                    })
                    .to_string(),
                );
                let Some(answer) = extension.on_event_at(event, &host, index).await else {
                    break;
                };
                match answer {
                    Ok(ExtensionReply::Boundary(edit)) => {
                        if let Some(replacement) = edit.entries {
                            entries = replacement;
                        }
                        if let Some(replacement) = edit.continue_run {
                            continue_run = replacement;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => errors.push(error),
                }
                match build(&entries) {
                    Ok(preview) => {
                        context = preview;
                        valid = true;
                    }
                    Err(message) => {
                        valid = false;
                        errors.push(ExtensionError::new(
                            path.clone(),
                            tag,
                            format!("Invalid boundary entries: {message}"),
                        ));
                    }
                }
            }
        }
        Ok(BoundaryDispatchResult {
            entries: if valid { entries } else { Vec::new() },
            continue_run: valid && continue_run,
            context,
            valid,
        })
    }

    /// Transforms thread through `input` handlers; `handled` stops the chain.
    pub async fn emit_input(
        &mut self,
        text: &str,
        images: &[ImageContent],
        source: InputSource,
        streaming_behavior: Option<&str>,
    ) -> InputDecision {
        let host = self.host();
        self.bridge.refresh(&host);
        let mut current_text = text.to_owned();
        let mut current_images = images.to_vec();
        let errors = &mut self.errors;
        for extension in self.extensions.extensions_mut().iter_mut() {
            for index in 0.. {
                let event = ExtensionEvent::Input {
                    source,
                    text: current_text.clone(),
                    images: current_images.clone(),
                    streaming_behavior: streaming_behavior.map(str::to_owned),
                };
                let Some(answer) = extension.on_event_at(&event, &host, index).await else {
                    break;
                };
                match answer {
                    Ok(ExtensionReply::Input(InputDecision::Handled)) => {
                        return InputDecision::Handled;
                    }
                    Ok(ExtensionReply::Input(InputDecision::Transform { text, images })) => {
                        current_text = text;
                        if let Some(images) = images {
                            current_images = images;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => errors.push(error),
                }
            }
        }
        if current_text != text || current_images != images {
            InputDecision::Transform {
                text: current_text,
                images: Some(current_images),
            }
        } else {
            InputDecision::Continue
        }
    }

    /// The first decided `project_trust` answer wins; `undecided` falls through.
    pub async fn emit_project_trust(&mut self, cwd: &str) -> Option<TrustAnswer> {
        let host = self.host();
        self.bridge.refresh(&host);
        let event = ExtensionEvent::ProjectTrust {
            cwd: cwd.to_owned(),
        };
        let errors = &mut self.errors;
        for extension in self.extensions.extensions_mut().iter_mut() {
            for index in 0.. {
                let Some(answer) = extension.on_event_at(&event, &host, index).await else {
                    break;
                };
                match answer {
                    Ok(ExtensionReply::Trust(answer)) if answer.is_decided() => {
                        return Some(answer);
                    }
                    Ok(_) => {}
                    Err(error) => errors.push(error),
                }
            }
        }
        None
    }

    /// Emits `session_shutdown` and reports whether anyone was listening.
    pub async fn emit_session_shutdown(&mut self) -> bool {
        if !self.has_handlers("session_shutdown") {
            return false;
        }
        self.emit(&ExtensionEvent::SessionShutdown {
            by_extension: false,
        })
        .await;
        true
    }

    fn host(&self) -> RunnerHost {
        RunnerHost {
            cwd: self.cwd.clone(),
            mode: self.host.mode,
            idle: self.host.idle,
            project_trusted: self.host.project_trusted,
            session_id: self.host.session_id.clone(),
            session_file: self.host.session_file.clone(),
            model: self.host.model.clone(),
        }
    }
}

/// Resolves registered commands to the names a user types, `resolveRegisteredCommands`.
///
/// A name two extensions registered is suffixed with its occurrence (`cmd:1`, `cmd:2`), and a suffix
/// that is still taken is bumped until one is free. Free rather than a method because the session's
/// runtime asks the same question from `&self` while the runner's own table is behind its lock, and
/// both must give the same answer.
#[must_use]
pub fn resolve_commands(
    commands: &[crate::extensions::js::api::CommandSpec],
) -> Vec<ResolvedCommand> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for command in commands {
        *counts.entry(command.name.as_str()).or_default() += 1;
    }
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let mut taken: Vec<String> = Vec::new();
    commands
        .iter()
        .map(|command| {
            let occurrence = {
                let slot = seen.entry(command.name.as_str()).or_default();
                *slot += 1;
                *slot
            };
            let mut invocation_name = if counts.get(command.name.as_str()).copied().unwrap_or(0) > 1
            {
                format!("{}:{occurrence}", command.name)
            } else {
                command.name.clone()
            };
            if taken.contains(&invocation_name) {
                let mut suffix = occurrence;
                loop {
                    suffix += 1;
                    let candidate = format!("{}:{suffix}", command.name);
                    if !taken.contains(&candidate) {
                        invocation_name = candidate;
                        break;
                    }
                }
            }
            taken.push(invocation_name.clone());
            ResolvedCommand {
                name: command.name.clone(),
                invocation_name,
                description: command.description.clone(),
                owner: command.owner.clone(),
            }
        })
        .collect()
}

/// Re-attaches the replayed prompt and tools after a `context` handler changed the conversation.
fn replay_system_message(
    current: &[AgentMessage],
    returned: Vec<AgentMessage>,
) -> Vec<AgentMessage> {
    let llm = crate::messages::convert_to_llm(current);
    match dpi_ai_core::transcript::get_current_system_message(&llm) {
        Some(head) => {
            let mut restored = vec![AgentMessage::system(head)];
            restored.extend(returned);
            restored
        }
        None => returned,
    }
}

/// The prompt a `before_agent_start` handler reads, freshly rendered after every earlier override.
fn render_prompt(options: &NormalizedBuildSystemPromptOptions) -> String {
    match &options.force_system_prompt {
        Some(forced) => forced.clone(),
        None => build_system_prompt(&options.as_options(), "").unwrap_or_default(),
    }
}

/// The `systemPromptOptions` object dpi hands a `before_agent_start` handler.
fn prompt_options_json(options: &NormalizedBuildSystemPromptOptions) -> JsonValue {
    serde_json::json!({
        "cwd": options.cwd,
        "selectedTools": options.selected_tools,
        "customPrompt": options.custom_prompt,
        "forceSystemPrompt": options.force_system_prompt,
        "appendSystemPrompt": options.append_system_prompt,
        // The rendered section texts, which a handler edits in place
        // (`event.systemPromptOptions.sections.tool_guidance = ...` in the original and in
        // `examples/extensions/prompt-customizer.ts`). Without this the member is `undefined` and the
        // handler throws.
        "sections": options.sections,
    })
    .into()
}

/// Adds one extension's paths to the accumulated result, tagged with where they came from.
fn push_paths(target: &mut Vec<OfferedPath>, paths: Vec<String>, extension_path: &str) {
    target.extend(paths.into_iter().map(|path| OfferedPath {
        path,
        extension_path: extension_path.to_owned(),
    }));
}

/// The drafts a boundary handler sees. Custom drafts are the shape scripted extensions write;
/// session-native drafts are not JSON values and are not part of the handler's preview.
fn drafts_json(entries: &[SessionBoundaryDraft]) -> Json {
    Json::Array(
        entries
            .iter()
            .map(|entry| match entry {
                SessionBoundaryDraft::Custom {
                    custom_type,
                    data,
                } => serde_json::json!({
                    "type": "custom",
                    "customType": custom_type,
                    "data": data.as_ref().map(|data| Json::from(data.clone())).unwrap_or(Json::Null),
                }),
                _ => serde_json::json!({ "type": "custom", "customType": "" }),
            })
            .collect(),
    )
}
