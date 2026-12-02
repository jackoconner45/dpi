// The set of scripted extensions, dispatched as one and indistinguishable from compiled ones.
//
// The dispatcher's job is dpi's `ExtensionRunner.emit`: for each extension, for each handler registered
// for the event, await it in order; a failure is reported against that extension and dispatch
// continues; the last non-undefined reply wins for the reply kinds where that rule applies.
//
// ## One type for both backends
//
// [`crate::extensions::Extension`] is the seam. A compiled extension implements it directly; a
// JavaScript one is wrapped by [`ScriptedExtension`] below, which is four lines of delegation. The
// registry holds `Box<dyn Extension>` and never asks which is which, so the compiled path adds no
// QuickJS cost and the scripted path adds no second dispatcher.
//
// ## Discovery
//
// Pi's rules, ported as data: two directories, one level deep, `.js` and `.ts` files directly, and a
// subdirectory that has either `index.ts`/`index.js` or a `package.json` whose `pi.extensions` array
// names entry points. No recursion beyond one level, because dpi has none - a package that needs
// structure declares it in its manifest.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value as Json;

use crate::core::agent_session::extensions::{
    HandlerCompaction, HandlerSummary, SessionBoundaryDraft,
};
use crate::extensions::js::api::{ApiDiagnostic, HostBridge};
use crate::extensions::js::engine::{JsExtension, JsLoadError};
use crate::extensions::{
    Extension, ExtensionError, ExtensionEvent, ExtensionHost, ExtensionReply, TrustAnswer,
};
use crate::utils::paths::sorted_dir_entries;

/// One JavaScript extension, adapted to the compiled path's trait.
///
/// The adapter exists so the dispatcher has one type to hold. It is deliberately mechanical: the
/// engine owns the thread and the marshalling, and this only translates the trait's call into a
/// message.
pub struct ScriptedExtension {
    inner: JsExtension,
}

impl ScriptedExtension {
    /// Wraps a loaded engine.
    #[must_use]
    pub fn new(inner: JsExtension) -> Self {
        Self { inner }
    }

    /// The file it was loaded from.
    #[must_use]
    pub fn path(&self) -> &str {
        self.inner.path()
    }

    /// What the extension registered, as `(kind, name)`.
    #[must_use]
    pub fn registrations(&self) -> Vec<(String, String)> {
        self.inner.registrations()
    }

    /// The diagnostics raised so far.
    #[must_use]
    pub fn diagnostics(&self) -> Vec<ApiDiagnostic> {
        self.inner.diagnostics()
    }
}

#[async_trait]
impl Extension for ScriptedExtension {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn path(&self) -> &str {
        self.inner.path()
    }

    async fn on_event(
        &mut self,
        event: &ExtensionEvent,
        _host: &dyn ExtensionHost,
    ) -> Result<ExtensionReply, ExtensionError> {
        let replies = self.inner.emit(event).await?;
        // dpi's rule for every reply kind that is a value rather than a decision: the last non-undefined
        // reply wins. The thread returns the handlers' values in registration order, so the last one
        // here is the last handler's.
        let Some(last) = replies.last() else {
            return Ok(ExtensionReply::None);
        };
        Ok(reply_from_json(event.tag(), last))
    }

    fn handler_count(&self, tag: &str) -> usize {
        // The table lives on the extension's thread, so this reads the host's copy of it rather than
        // blocking to ask: the copy is written at load and after every dispatch, and a handler that
        // registers another handler cannot be awaited from a `&self` predicate.
        if self.inner.has_handler(tag) { 1 } else { 0 }
    }

    async fn on_event_at(
        &mut self,
        event: &ExtensionEvent,
        _host: &dyn ExtensionHost,
        index: usize,
    ) -> Option<Result<ExtensionReply, ExtensionError>> {
        // `Ok(None)` is the engine's "no handler at this index", which ends the extension's part
        // of the loop. A handler that returned `null` is `Ok(Some(Json::Null))`: no opinion, but it
        // still occupies that index.
        match self.inner.emit_one(event, index).await? {
            Ok(Some(value)) => Some(Ok(reply_from_json(event.tag(), &value))),
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }
    }

    async fn call_tool(
        &mut self,
        tool: &str,
        parameters: &dpi_ai_core::JsonValue,
    ) -> Option<Result<dpi_ai_core::JsonValue, ExtensionError>> {
        // The prelude's `__callTool` runs the definition's own `execute`, so the whole dpi tool body
        // (validation aside) runs inside the extension, and what comes back is its result.
        let parameters: Json = serde_json::from_str(&parameters.to_json_text()).ok()?;
        Some(
            self.inner
                .call_tool(tool, &parameters)
                .await
                .map(dpi_ai_core::JsonValue::from),
        )
    }

    async fn call_command(
        &mut self,
        name: &str,
        args: &str,
    ) -> Option<Result<dpi_ai_core::JsonValue, ExtensionError>> {
        Some(
            self.inner
                .call_command(name, args)
                .await
                .map(dpi_ai_core::JsonValue::from),
        )
    }

    /// The renderer's tree, asked of the extension's thread.
    ///
    /// The renderer is a closure in the VM, so the only thing this side can do is ask: the engine posts
    /// `Request::UiRender`, the thread runs `__runRenderer`, and the tree comes back as JSON. `None` is
    /// "no opinion" - no renderer of that name, or one that returned `undefined` or threw - and the
    /// caller draws its default row.
    fn render_ui(
        &mut self,
        kind: &str,
        name: &str,
        payload: &dpi_ai_core::JsonValue,
        options: &dpi_ai_core::JsonValue,
    ) -> Result<Option<dpi_ai_core::JsonValue>, ExtensionError> {
        let payload: Json = serde_json::from_str(&payload.to_json_text()).unwrap_or(Json::Null);
        let options: Json = serde_json::from_str(&options.to_json_text()).unwrap_or(Json::Null);
        self.inner
            .render_ui(kind, name, &payload, &options)
            .map(|tree| tree.map(dpi_ai_core::JsonValue::from))
            // A thread that is gone, or an answer that was not JSON: the caller draws the default row,
            // and the reason rides along so a diagnostic can name it.
            .map_err(|message| {
                ExtensionError::new(self.inner.name(), format!("{kind}:{name}"), message)
            })
    }

    /// One key sequence to the custom component, asked of the extension's thread.
    ///
    /// The component is a closure in the VM, so the host posts `Request::UiInput` and the thread runs
    /// `__runInput`. `None` means no component of that kind is installed, which is when the built-in
    /// editor keeps the keystroke.
    fn input_ui(
        &mut self,
        kind: &str,
        input: &str,
    ) -> Result<Option<dpi_ai_core::JsonValue>, ExtensionError> {
        self.inner
            .input_ui(kind, input)
            .map(|answer| answer.map(dpi_ai_core::JsonValue::from))
            .map_err(|message| {
                ExtensionError::new(self.inner.name(), format!("{kind}:input"), message)
            })
    }

    fn renderer_types(&mut self, kind: &str) -> Vec<String> {
        self.inner.renderer_types(kind)
    }
}

/// Reads an array of strings, treating anything else as empty.
fn string_array(value: Option<&Json>) -> Vec<String> {
    value
        .and_then(Json::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(Json::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Converts a `serde_json` value into the workspace's own JSON type.
fn json_to_core(value: &Json) -> dpi_ai_core::JsonValue {
    dpi_ai_core::JsonValue::from(value.clone())
}

/// The transcript entries a boundary handler asked for.
fn boundary_drafts(value: &Json) -> Vec<SessionBoundaryDraft> {
    let Some(entries) = value.as_array() else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| match entry.get("type").and_then(Json::as_str)? {
            "custom" => Some(SessionBoundaryDraft::Custom {
                custom_type: entry
                    .get("customType")
                    .and_then(Json::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                data: entry.get("data").map(json_to_core),
            }),
            "customMessage" => {
                let message = extension_message_from(entry);
                Some(SessionBoundaryDraft::CustomMessage {
                    custom_type: message.custom_type,
                    content: message.content,
                    display: message.display,
                    details: message.details,
                })
            }
            _ => None,
        })
        .collect()
}

/// A compaction a `session_before_compact` handler supplied, which replaces the summarizer call.
fn handler_compaction(value: &Json) -> Option<HandlerCompaction> {
    if !value.is_object() {
        return None;
    }
    Some(HandlerCompaction {
        summary: value
            .get("summary")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned(),
        first_kept_entry_id: value
            .get("firstKeptEntryId")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned(),
        tokens_before: value
            .get("tokensBefore")
            .and_then(Json::as_f64)
            .unwrap_or(0.0),
        usage: value
            .get("usage")
            .and_then(|usage| serde_json::from_value(usage.clone()).ok()),
        details: value.get("details").map(json_to_core),
    })
}

/// A branch summary a `session_before_tree` handler supplied.
fn handler_summary(value: &Json) -> Option<HandlerSummary> {
    if !value.is_object() {
        return None;
    }
    Some(HandlerSummary {
        summary: value
            .get("summary")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned(),
        details: value.get("details").map(json_to_core),
        usage: value
            .get("usage")
            .and_then(|usage| serde_json::from_value(usage.clone()).ok()),
    })
}

/// Turns a handler's JSON reply into the contract's reply, per the event that produced it.
///
/// A reply of the wrong shape for the event is ignored rather than rejected, which is dpi's behaviour:
/// a handler's return value is an offer, and returning something the event does not accept leaves the
/// event unchanged. `shutdown` and `modify` style returns are carried where the contract has them.
#[must_use]
pub fn reply_from_json(tag: &str, reply: &Json) -> ExtensionReply {
    if reply.is_null() {
        return ExtensionReply::None;
    }
    match tag {
        // These events answer with a cancellation decision.
        "session_before_switch" | "session_before_fork" => {
            if reply.get("cancel").and_then(Json::as_bool) == Some(true) {
                return ExtensionReply::Cancel {
                    reason: reply
                        .get("reason")
                        .and_then(Json::as_str)
                        .map(str::to_owned),
                };
            }
            ExtensionReply::None
        }
        // A boundary handler replaces the drafts and the continue flag, member by member. A bare
        // veto is a different answer and is kept for callers that only refuse the boundary.
        "turn_end" | "agent_before_settle" => {
            let entries = reply.get("entries").map(boundary_drafts);
            let continue_run = reply.get("continue").and_then(Json::as_bool);
            if entries.is_some() || continue_run.is_some() {
                return ExtensionReply::Boundary(crate::extensions::reply::BoundaryEdit {
                    entries,
                    continue_run,
                });
            }
            if reply.get("veto").and_then(Json::as_bool) == Some(true) {
                ExtensionReply::Veto {
                    reason: reply
                        .get("reason")
                        .and_then(Json::as_str)
                        .map(str::to_owned),
                }
            } else {
                ExtensionReply::None
            }
        }
        // A tool call may be blocked. dpi's flag is `terminate`; the older spelling is accepted too.
        "tool_call" => {
            if reply.get("block").and_then(Json::as_bool) == Some(true) {
                return ExtensionReply::Block(crate::extensions::ToolCallVeto {
                    reason: reply
                        .get("reason")
                        .and_then(Json::as_str)
                        .map(str::to_owned),
                    end_turn: reply
                        .get("terminate")
                        .or_else(|| reply.get("endTurn"))
                        .and_then(Json::as_bool)
                        == Some(true),
                });
            }
            // dpi has no reply member for edited arguments: a handler mutates `event.input` in place and
            // the caller's own arguments object is what the tool runs with. The prelude detects that
            // mutation and hands the whole event back, so a reply whose `type` is this event's tag and
            // which carries `input` is the edited event. A handler that returns `{ input }` alone is
            // ignored, which is what dpi does with it.
            match reply.get("input") {
                Some(input)
                    if !input.is_null()
                        && reply.get("type").and_then(Json::as_str) == Some("tool_call") =>
                {
                    ExtensionReply::ToolCallInput(json_to_core(input))
                }
                _ => ExtensionReply::None,
            }
        }
        // A partial replacement: the original's `ToolResultEventResult` declares every member
        // optional, so a handler that only redacts `content` keeps the tool's details and usage.
        "tool_result" => {
            let edit = crate::extensions::ToolResultEdit {
                content: reply
                    .get("content")
                    .and_then(|content| serde_json::from_value(content.clone()).ok()),
                details: reply.get("details").map(json_to_core),
                structured_content: reply.get("structuredContent").map(json_to_core),
                is_error: reply.get("isError").and_then(Json::as_bool),
                usage: reply
                    .get("usage")
                    .and_then(|usage| serde_json::from_value(usage.clone()).ok()),
            };
            if edit.is_empty() {
                ExtensionReply::None
            } else {
                ExtensionReply::ToolResult(edit)
            }
        }
        // The context events answer with a replacement conversation.
        "context" | "context_with_system" => match reply.get("messages") {
            Some(messages) => match serde_json::from_value(messages.clone()) {
                Ok(messages) => ExtensionReply::Messages(messages),
                Err(_) => ExtensionReply::None,
            },
            None => ExtensionReply::None,
        },
        // The five editing events. Each answer is partial, so a handler that returns nothing keeps
        // what it did not replace.
        "message_end" => match reply.get("message") {
            Some(message) => match agent_message_from(&json_to_core(message)) {
                Some(message) => ExtensionReply::Message(message),
                None => ExtensionReply::None,
            },
            None => ExtensionReply::None,
        },
        "before_agent_start" => {
            let contribution = crate::extensions::BeforeAgentStartReply {
                message: reply.get("message").map(extension_message_from),
                system_prompt: reply
                    .get("systemPrompt")
                    .and_then(Json::as_str)
                    .map(str::to_owned),
                system_prompt_options: reply.get("systemPromptOptions").cloned(),
            };
            if contribution.message.is_none()
                && contribution.system_prompt.is_none()
                && contribution.system_prompt_options.is_none()
            {
                ExtensionReply::None
            } else {
                ExtensionReply::BeforeAgentStart(contribution)
            }
        }
        "input" => match reply.get("action").and_then(Json::as_str) {
            // `handled` short-circuits every later handler: no prompt follows.
            Some("handled") => ExtensionReply::Input(
                crate::core::agent_session::extensions::InputDecision::Handled,
            ),
            Some("transform") => ExtensionReply::Input(
                crate::core::agent_session::extensions::InputDecision::Transform {
                    text: reply
                        .get("text")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    images: reply
                        .get("images")
                        .and_then(|images| serde_json::from_value(images.clone()).ok()),
                },
            ),
            _ => ExtensionReply::None,
        },
        // `session_before_compact` and `session_before_tree` answer with a cancellation *and* a
        // summary, so they are read before the plain-cancellation arm above can swallow them.
        "session_before_compact" => {
            let cancel = reply.get("cancel").and_then(Json::as_bool) == Some(true);
            ExtensionReply::BeforeCompact(crate::extensions::BeforeCompactReply {
                cancel,
                reason: reply
                    .get("reason")
                    .and_then(Json::as_str)
                    .map(str::to_owned),
                summary: reply
                    .get("summary")
                    .and_then(Json::as_str)
                    .map(str::to_owned),
                compaction: reply.get("compaction").and_then(handler_compaction),
            })
        }
        "session_before_tree" => {
            let cancel = reply.get("cancel").and_then(Json::as_bool) == Some(true);
            let summary = reply.get("summary");
            ExtensionReply::BeforeTree(crate::extensions::BeforeTreeReply {
                cancel,
                reason: reply
                    .get("reason")
                    .and_then(Json::as_str)
                    .map(str::to_owned),
                summary: summary.and_then(Json::as_str).map(str::to_owned),
                handler_summary: summary.and_then(handler_summary),
                custom_instructions: reply
                    .get("customInstructions")
                    .and_then(Json::as_str)
                    .map(str::to_owned),
                replace_instructions: reply.get("replaceInstructions").and_then(Json::as_bool),
                label: reply.get("label").and_then(Json::as_str).map(str::to_owned),
            })
        }
        "project_trust" => {
            let Some(trusted) = reply
                .get("trusted")
                .or_else(|| reply.get("trust"))
                .and_then(Json::as_str)
            else {
                return ExtensionReply::None;
            };
            let answer = match trusted {
                "yes" => TrustAnswer::Yes,
                "no" => TrustAnswer::No,
                "undecided" => TrustAnswer::Undecided,
                _ => return ExtensionReply::None,
            };
            ExtensionReply::Trust(
                answer.with_remember(reply.get("remember").and_then(Json::as_bool) == Some(true)),
            )
        }
        // `ResourcesDiscoverResult` is three optional path arrays; a missing one means "no
        // contribution", so it reads as empty rather than as a failure.
        "resources_discover" => ExtensionReply::Resources(crate::extensions::ResourcePaths {
            skill_paths: string_array(reply.get("skillPaths")),
            prompt_paths: string_array(reply.get("promptPaths")),
            theme_paths: string_array(reply.get("themePaths")),
        }),
        "before_provider_request" => ExtensionReply::Payload(json_to_core(reply)),
        "cache_warming_decision" => match reply.get("action").and_then(Json::as_str) {
            Some(action) => ExtensionReply::CacheWarming {
                action: action.to_owned(),
            },
            None => ExtensionReply::None,
        },
        // dpi accepts exactly one of `operations` and `result`, both objects. A handler that returns
        // anything else is reported by the runner and leaves local execution in place.
        "user_bash" => {
            let operations = reply.get("operations").filter(|value| value.is_object());
            let result = reply.get("result").filter(|value| value.is_object());
            if operations.is_some() != result.is_some() {
                ExtensionReply::UserBash(json_to_core(reply))
            } else {
                ExtensionReply::None
            }
        }
        _ => ExtensionReply::None,
    }
}

/// What one dispatch produced.
#[derive(Debug, Default)]
pub struct DispatchOutcome {
    /// The replies that applied to the event, in extension order.
    pub replies: Vec<ExtensionReply>,
    /// The failures, which are reported rather than propagated.
    pub errors: Vec<ExtensionError>,
}

impl DispatchOutcome {
    /// The last reply that was not `None`, which is dpi's "last handler wins" rule.
    #[must_use]
    pub fn last_reply(&self) -> ExtensionReply {
        self.replies
            .iter()
            .rev()
            .find(|reply| **reply != ExtensionReply::None)
            .cloned()
            .unwrap_or(ExtensionReply::None)
    }

    /// Whether any extension vetoed or cancelled, and the reason given.
    #[must_use]
    pub fn veto_reason(&self) -> Option<Option<String>> {
        self.replies.iter().find_map(|reply| match reply {
            ExtensionReply::Veto { reason } => Some(reason.clone()),
            _ => None,
        })
    }
}

/// The loaded extensions and their shared dispatch.
pub struct ScriptedExtensions {
    extensions: Vec<Box<dyn Extension>>,
    host: Arc<HostBridge>,
}

impl ScriptedExtensions {
    /// An empty set over `host`.
    #[must_use]
    pub fn new(host: Arc<HostBridge>) -> Self {
        Self {
            extensions: Vec::new(),
            host,
        }
    }

    /// Adds a compiled extension.
    pub fn add(&mut self, extension: Box<dyn Extension>) {
        self.extensions.push(extension);
    }

    /// Loads a JavaScript extension from `source`, adding it on success.
    ///
    /// # Errors
    ///
    /// [`JsLoadError`] from the engine. A failed load adds nothing, which is dpi's behaviour: an
    /// extension whose initialisation threw is reported and absent, never half-registered.
    pub fn add_scripted(
        &mut self,
        name: impl Into<String>,
        path: impl Into<String>,
        source: &str,
    ) -> Result<(), JsLoadError> {
        let engine = JsExtension::load(name, path, source, Arc::clone(&self.host))?;
        self.extensions
            .push(Box::new(ScriptedExtension::new(engine)));
        Ok(())
    }

    /// The loaded extensions, in load order.
    #[must_use]
    pub fn extensions(&self) -> &[Box<dyn Extension>] {
        &self.extensions
    }

    /// The loaded extensions, in load order, for a dispatcher that must drive them one at a time.
    ///
    /// The batch [`Self::dispatch`] hands every extension the same event, which is right for the
    /// events whose handlers only observe. The events whose handlers *edit* - `context`, `input`,
    /// `tool_result`, `message_end`, the boundary pair - need one extension at a time so the running
    /// state can be rebuilt between them, which is what the runner uses this for.
    pub fn extensions_mut(&mut self) -> &mut [Box<dyn Extension>] {
        &mut self.extensions
    }

    /// How many extensions are loaded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.extensions.len()
    }

    /// Whether no extension is loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.extensions.is_empty()
    }

    /// The loaded extensions' names, in load order.
    #[must_use]
    pub fn names(&self) -> Vec<&str> {
        self.extensions
            .iter()
            .map(|extension| extension.name())
            .collect()
    }

    /// Dispatches one event to every extension.
    ///
    /// Sequential, as dpi's `emit` is: each handler's result is awaited before the next runs, because a
    /// later handler may depend on an earlier one's side effect (a `context` handler that prunes, then
    /// one that summarises). A failure is collected and dispatch continues.
    pub async fn dispatch(
        &mut self,
        event: &ExtensionEvent,
        host: &dyn ExtensionHost,
    ) -> DispatchOutcome {
        // Every scripted extension's bridge reports the dispatching host, not the one it loaded under.
        self.host.refresh(host);
        let mut outcome = DispatchOutcome::default();
        for extension in &mut self.extensions {
            match extension.on_event(event, host).await {
                Ok(reply) => outcome.replies.push(reply),
                Err(error) => outcome.errors.push(error),
            }
        }
        // A handler may have registered an MCP server; applying the queue here is what lets a batch
        // dispatch reach the registry too, not only the runner's per-event `emit`.
        self.host.apply_mcp_server_requests();
        outcome
    }
}

/// One discovered extension entry point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredExtension {
    /// The file to load.
    pub path: PathBuf,
    /// The name a diagnostic uses, which is the file stem or the declaring package's name.
    pub name: String,
}

/// The directories dpi scans, in its order.
///
/// Project-local first, then the agent directory, then configured paths - dpi's `addPaths` order, which
/// decides which extension wins when two register the same tool name.
#[must_use]
pub fn extension_directories(cwd: &Path, agent_dir: &Path) -> Vec<PathBuf> {
    // `.pi` is `config.ts`'s `CONFIG_DIR_NAME`.
    vec![
        cwd.join(".dpi").join("extensions"),
        agent_dir.join("extensions"),
    ]
}

/// Discovers extensions in one directory, one level deep, by dpi's rules.
///
/// Returns an empty list when the directory is absent or unreadable, which is dpi's `catch` branch: a
/// missing extensions directory is normal and not an error.
#[must_use]
pub fn discover_in_dir(dir: &Path) -> Vec<DiscoveredExtension> {
    // `readdirSync` order is byte-sorted names, and the order decides which extension registers a tool
    // name first when two declare it.
    let Ok(entries) = sorted_dir_entries(dir) else {
        return Vec::new();
    };
    let mut discovered = Vec::new();
    for (name, file_type) in entries {
        let path = dir.join(&name);
        // Direct files: a `.js` or `.ts` file in the directory.
        if file_type.is_file() || file_type.is_symlink() {
            if path.is_file() && is_extension_file(&path) {
                discovered.push(DiscoveredExtension {
                    name: extension_name(&path),
                    path,
                });
            }
            continue;
        }
        // A subdirectory: its manifest's entries, or its index file.
        if file_type.is_dir() {
            for entry_path in resolve_extension_entries(&path) {
                discovered.push(DiscoveredExtension {
                    name: extension_name(&entry_path),
                    path: entry_path,
                });
            }
        }
    }
    discovered
}

/// Discovers extensions across every standard location, de-duplicated by resolved path.
#[must_use]
pub fn discover(cwd: &Path, agent_dir: &Path, configured: &[PathBuf]) -> Vec<DiscoveredExtension> {
    let mut seen = std::collections::HashSet::new();
    let mut discovered = Vec::new();
    let mut push = |found: DiscoveredExtension, discovered: &mut Vec<DiscoveredExtension>| {
        if seen.insert(found.path.clone()) {
            discovered.push(found);
        }
    };

    for dir in extension_directories(cwd, agent_dir) {
        for found in discover_in_dir(&dir) {
            push(found, &mut discovered);
        }
    }

    for configured_path in configured {
        if configured_path.is_dir() {
            let entries = resolve_extension_entries(configured_path);
            if entries.is_empty() {
                for found in discover_in_dir(configured_path) {
                    push(found, &mut discovered);
                }
            } else {
                for entry_path in entries {
                    push(
                        DiscoveredExtension {
                            name: extension_name(&entry_path),
                            path: entry_path,
                        },
                        &mut discovered,
                    );
                }
            }
            continue;
        }
        push(
            DiscoveredExtension {
                name: extension_name(configured_path),
                path: configured_path.clone(),
            },
            &mut discovered,
        );
    }

    discovered
}

/// Whether a file name is one dpi loads.
fn is_extension_file(path: &Path) -> bool {
    // `.js` and `.ts`. A `.ts` file is erased to JavaScript before QuickJS sees it, so it is a first-class
    // extension rather than a second copy of a compiled one. `.tsx` is not accepted: erasing types leaves
    // the JSX in place and QuickJS cannot parse JSX, and no transform for it is linked in.
    matches!(
        path.extension().and_then(std::ffi::OsStr::to_str),
        Some("js" | "ts")
    )
}

/// The name a diagnostic uses: the file stem, which is what dpi shows for a plain file.
fn extension_name(path: &Path) -> String {
    path.file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("extension")
        .to_owned()
}

/// A directory's entry points: its `pi.extensions` manifest first, then `index.ts` or `index.js`.
pub(crate) fn resolve_extension_entries(dir: &Path) -> Vec<PathBuf> {
    let manifest_path = dir.join("package.json");
    if let Ok(text) = std::fs::read_to_string(&manifest_path) {
        if let Ok(manifest) = serde_json::from_str::<Json>(&text) {
            // dpi reads `dpi.extensions` through `readPiManifest`, which tolerates a missing or
            // non-array member by treating it as absent.
            let declared = manifest
                .get("dpi")
                .and_then(|dpi| dpi.get("extensions"))
                .and_then(Json::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(Json::as_str)
                        .map(|entry| dir.join(entry))
                        .filter(|path| path.exists())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if !declared.is_empty() {
                return declared;
            }
        }
    }

    // `index.ts` before `index.js`, which is the original's order.
    for index in ["index.ts", "index.js"] {
        let candidate = dir.join(index);
        if candidate.exists() {
            return vec![candidate];
        }
    }
    Vec::new()
}

/// An `AgentMessage` from the crate's JSON value, for a reply that carries one.
fn agent_message_from(value: &dpi_ai_core::JsonValue) -> Option<dpi_agent::AgentMessage> {
    serde_json::from_str(&value.to_json_text()).ok()
}

/// The message a `before_agent_start` handler asked the run to append.
///
/// Read off the payload the handler returned rather than typed, because the original's
/// `Pick<CustomMessage, "customType" | "content" | "display" | "details">` is a shape, not a nominal
/// type, and an extension writes it as an object literal.
fn extension_message_from(
    value: &Json,
) -> crate::core::agent_session::extensions::ExtensionMessage {
    let content = value
        .get("content")
        .map(json_to_core)
        .unwrap_or(dpi_ai_core::JsonValue::Null);
    let content = match &content {
        dpi_ai_core::JsonValue::String(text) => crate::messages::MessageContent::Text(text.clone()),
        dpi_ai_core::JsonValue::Array(_) => match serde_json::from_str::<
            Vec<dpi_ai_core::content::UserContentBlock>,
        >(&content.to_json_text())
        {
            Ok(blocks) => crate::messages::MessageContent::Blocks(blocks),
            Err(_) => crate::messages::MessageContent::Blocks(Vec::new()),
        },
        _ => crate::messages::MessageContent::Blocks(Vec::new()),
    };
    crate::core::agent_session::extensions::ExtensionMessage {
        custom_type: value
            .get("customType")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned(),
        content,
        display: value
            .get("display")
            .and_then(Json::as_bool)
            .unwrap_or(false),
        details: value.get("details").map(json_to_core),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Extension discovery lists a directory's files in `readdirSync` order.
    #[test]
    fn discovery_lists_extensions_in_readdir_order() {
        let dir = std::env::temp_dir().join(format!("dpi-js-ext-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Created in reverse order: a filesystem that returns creation order would list `zeta` first.
        for name in ["zeta.js", "mid.js", "alpha.js"] {
            std::fs::write(dir.join(name), "export default 1;\n").unwrap();
        }
        let names: Vec<String> = discover_in_dir(&dir)
            .into_iter()
            .map(|found| found.name)
            .collect();
        assert_eq!(names, ["alpha", "mid", "zeta"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn discovery_accepts_typescript_and_prefers_index_ts() {
        let dir = std::env::temp_dir().join(format!("dpi-js-ext-ts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("typed")).unwrap();
        std::fs::create_dir_all(dir.join("jsdir")).unwrap();
        std::fs::write(dir.join("alpha.ts"), "export default 1;\n").unwrap();
        std::fs::write(dir.join("beta.js"), "export default 1;\n").unwrap();
        // JSX has no transform here, so `.tsx` is not an extension even though dpi's discovery accepts it.
        std::fs::write(dir.join("gamma.tsx"), "export default <div />;\n").unwrap();
        std::fs::write(dir.join("typed/index.ts"), "export default 1;\n").unwrap();
        std::fs::write(dir.join("typed/index.js"), "export default 2;\n").unwrap();
        std::fs::write(dir.join("jsdir/index.js"), "export default 1;\n").unwrap();

        let discovered = discover_in_dir(&dir);
        let names: Vec<&str> = discovered.iter().map(|found| found.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta", "index", "index"], "{discovered:?}");
        assert!(
            discovered[2].path.ends_with("jsdir/index.js"),
            "index.js is the fallback: {:?}",
            discovered[2].path
        );
        assert!(
            discovered[3].path.ends_with("typed/index.ts"),
            "index.ts wins over index.js: {:?}",
            discovered[3].path
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_reply_of_the_wrong_shape_is_ignored_not_rejected() {
        // A handler returning something the event does not accept leaves the event unchanged.
        assert_eq!(
            reply_from_json("turn_start", &serde_json::json!({ "anything": 1 })),
            ExtensionReply::None
        );
        assert_eq!(
            reply_from_json("tool_call", &serde_json::json!({ "block": false })),
            ExtensionReply::None
        );
    }

    #[test]
    fn a_block_needs_block_true() {
        let reply = reply_from_json(
            "tool_call",
            &serde_json::json!({ "block": true, "reason": "no", "endTurn": true }),
        );
        assert_eq!(
            reply,
            ExtensionReply::Block(crate::extensions::ToolCallVeto {
                reason: Some("no".to_owned()),
                end_turn: true,
            })
        );
    }

    #[test]
    fn a_cancellation_is_only_a_cancellation_when_cancel_is_true() {
        // `session_before_compact` answers with `BeforeCompactReply`, not a bare `Cancel`: the
        // original's result carries a summary as well as the decision, so a handler may replace the
        // summary a model would otherwise be asked for. `session_before_switch` has no such member and
        // keeps the plain cancellation.
        assert_eq!(
            reply_from_json("session_before_switch", &serde_json::json!({})),
            ExtensionReply::None
        );
        assert_eq!(
            reply_from_json(
                "session_before_switch",
                &serde_json::json!({ "cancel": true, "reason": "busy" })
            ),
            ExtensionReply::Cancel {
                reason: Some("busy".to_owned())
            }
        );
        assert_eq!(
            reply_from_json(
                "session_before_compact",
                &serde_json::json!({ "cancel": true, "reason": "busy", "summary": "s" })
            ),
            ExtensionReply::BeforeCompact(crate::extensions::BeforeCompactReply {
                cancel: true,
                reason: Some("busy".to_owned()),
                summary: Some("s".to_owned()),
                compaction: None,
            })
        );
    }

    #[test]
    fn null_is_no_opinion() {
        assert_eq!(
            reply_from_json("tool_call", &Json::Null),
            ExtensionReply::None
        );
    }

    #[test]
    fn the_last_non_none_reply_wins() {
        let outcome = DispatchOutcome {
            replies: vec![
                ExtensionReply::None,
                ExtensionReply::Payload(json_to_core(&serde_json::json!({ "a": 1 }))),
                ExtensionReply::Payload(json_to_core(&serde_json::json!({ "a": 2 }))),
                ExtensionReply::None,
            ],
            errors: Vec::new(),
        };
        assert_eq!(
            outcome.last_reply(),
            ExtensionReply::Payload(json_to_core(&serde_json::json!({ "a": 2 })))
        );
    }
}
