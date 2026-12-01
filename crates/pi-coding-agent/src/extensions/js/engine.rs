// The QuickJS side of a JavaScript extension: one VM, one thread, one channel to the host.
//
// A JavaScript extension is a file whose default export is a factory taking the `api` object
// (`export default function (api) { ... }` in Pi, adapted here to what the prelude installs). Loading
// it means: start the thread, create the runtime and context, install `__host`, evaluate the prelude,
// call the factory, and keep the handler table the prelude built.
//
// Later, an event is: serialize it to JSON, hand it to the thread, wait for the reply list. The thread
// runs the handlers through `__emit`, draining QuickJS's job queue so `async` handlers settle.
//
// ## Why the reply is a list
//
// Pi's `emit` awaits every handler for the event in registration order and the last non-undefined
// result wins. Several handlers per extension per event is normal, so the thread returns all of them
// and the caller applies Pi's rule. Doing that in Rust rather than in JS keeps "last wins" where the
// rest of the dispatcher already implements it.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

use pi_tui::autocomplete::AutocompleteItem;
use rquickjs::context::EvalOptions;
use rquickjs::{Context, Ctx, Function, Module, Runtime, Value};
use serde_json::Value as Json;
use tokio::sync::oneshot;

use crate::extensions::js::api::{ApiDiagnostic, HostBridge};
use crate::extensions::js::module_loader::ExtensionModules;
use crate::extensions::js::modules;
use crate::extensions::js::type_erasure::is_es_module;
use crate::extensions::{ExtensionError, ExtensionEvent};

/// The prelude, evaluated in every extension's context before its module.
const PRELUDE_SOURCE: &str = include_str!("prelude.js");

/// How much of the machine one extension's VM may use.
///
/// Pi imposes no limit: extensions are the user's own code, not model output, so a memory cap would be
/// a new failure mode rather than a safety property. The value here is therefore generous and exists
/// only so a runaway handler cannot take the process down silently - 512 MiB is far above what an
/// extension needs and far below the point where the OOM killer would choose the process anyway.
const MEMORY_LIMIT: usize = 512 * 1024 * 1024;

/// The stack a handler may use, matching the engine default for a trusted script.
const STACK_LIMIT: usize = 4 * 1024 * 1024;

thread_local! {
    /// The request channel of this thread's VM, reachable from the pump.
    ///
    /// A provider member that streams keeps this thread busy inside `__callProviderStream` for the
    /// length of the response. Without this, every event the host dispatches meanwhile - above all
    /// `message_start`/`message_update`, which the agent loop awaits before it publishes anything -
    /// waits behind the stream and the UI sees the whole answer at the end. The pump therefore keeps
    /// serving the queue while the provider's promise is suspended, which is the interleaving the
    /// original gets from its single event loop.
    static REQUEST_SOURCE: RefCell<Option<Rc<Receiver<Request>>>> = const { RefCell::new(None) };
    /// Requests the re-entrant pump cannot serve, put back for the dispatch loop.
    static REQUEST_BACKLOG: RefCell<VecDeque<Request>> = const { RefCell::new(VecDeque::new()) };
    /// How deep a provider stream call is; only inside one does the pump re-enter the queue.
    static STREAM_DEPTH: Cell<usize> = const { Cell::new(0) };
    /// This VM's extension name and path, which a re-entrant dispatch needs to report a failure
    /// exactly as the dispatch loop would.
    static EXTENSION_IDENTITY: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
}

/// What the host asks an extension's thread to do.
enum Request {
    /// Deliver an event and return the replies as JSON.
    Emit {
        json: String,
        reply: oneshot::Sender<EmitAnswer>,
    },
    /// Deliver an event to the handler at `index` only.
    EmitOne {
        json: String,
        index: usize,
        reply: oneshot::Sender<OneAnswer>,
    },
    /// Call one of the extension's registered tools, with its parameters as JSON.
    CallTool {
        name: String,
        params: String,
        reply: oneshot::Sender<Result<Json, String>>,
    },
    /// Call one function member of a provider this extension registered.
    ///
    /// A provider registration's functions (`streamSimple`, an OAuth flow, an image api) are VM
    /// values, so the composer cannot call one directly: it holds a handle that posts this request
    /// and waits for the answer. Answered on a `std::sync` channel rather than a `oneshot` because
    /// the caller is a blocking closure inside a stream member, not an async task.
    CallProvider {
        provider: String,
        member: String,
        arguments: String,
        reply: std::sync::mpsc::Sender<Result<Json, String>>,
    },
    /// Call a provider member that streams, forwarding each event as it is produced.
    ///
    /// The member returns an `AssistantMessageEventStream` and pushes into it over time, so the
    /// answer cannot be one JSON blob: `events` carries each event the prelude hands over
    /// (`__host.providerStreamEmit`), and `reply` says whether the call finished or threw. The
    /// reader on the caller's side translates them into the host's own stream while the call runs.
    CallProviderStream {
        provider: String,
        member: String,
        arguments: String,
        events: std::sync::mpsc::Sender<String>,
        reply: std::sync::mpsc::Sender<Result<(), String>>,
    },
    /// Run one of the extension's registered commands with its argument string.
    CallCommand {
        name: String,
        args: String,
        reply: oneshot::Sender<Result<Json, String>>,
    },
    /// Ask one registered command for its argument completions.
    ///
    /// `getArgumentCompletions` is a VM function and the TUI asks for completions synchronously
    /// while the user types, so the answer crosses on a `std::sync` channel: this is the same
    /// blocking shape as [`Request::UiRender`], and for the same reason.
    ArgumentCompletions {
        command: String,
        prefix: String,
        reply: std::sync::mpsc::Sender<Result<Option<Json>, String>>,
    },
    /// Run a registered message/entry/tool renderer and answer the component tree it produced.
    ///
    /// A renderer is a closure in the VM, so the host cannot call it; it asks the extension's own
    /// thread, which runs [`renderer_answer`]. `Ok(None)` is "no row of my own" - no renderer of that
    /// name, the renderer returned `undefined`, or it threw - and the caller draws its default row.
    /// Answered on a `std::sync` channel because the caller is the interactive mode's render path,
    /// which is synchronous, not a task.
    UiRender {
        kind: String,
        name: String,
        payload: String,
        options: String,
        reply: std::sync::mpsc::Sender<Result<Option<Json>, String>>,
    },
    /// Deliver one key sequence to a custom component (`setEditorComponent`), answered as JSON:
    /// `{ handled, text }`, or `{ none: true }` when no component of that kind is installed.
    UiInput {
        kind: String,
        input: String,
        reply: std::sync::mpsc::Sender<Result<Option<Json>, String>>,
    },
    /// Report the types this extension has a renderer for, in one kind.
    RendererTypes {
        kind: String,
        reply: std::sync::mpsc::Sender<Vec<String>>,
    },
    /// Deliver one event-bus message to a local handler, addressed by its token.
    EventBus {
        channel: String,
        token: u64,
        payload: String,
    },
    /// Report the event tags the extension has handlers for.
    ///
    /// Answered in a millisecond from the handler table, which is why the host asks the thread rather
    /// than keeping a copy: a handler may register another handler for a different tag while it runs,
    /// and a copy would answer from before that.
    HandlerTags {
        reply: std::sync::mpsc::Sender<Vec<String>>,
    },
    /// Stop the thread.
    Shutdown,
}

/// The answers one event produced.
#[derive(Debug)]
struct EmitAnswer {
    /// The reply list as the prelude produced it, or the failure that stopped it.
    json: Result<String, String>,
    /// The event tags the extension has handlers for, re-read after the dispatch.
    ///
    /// A handler may register another handler for a tag mid-run, so this is refreshed per event
    /// rather than only at load. It is the answer to Pi's `hasHandlers(tag)`, which the session reads
    /// to skip building a payload nobody wants.
    handler_tags: Vec<String>,
}

/// What loading produced, reported from the extension's thread.
struct LoadReport {
    /// The event tags the extension has handlers for.
    handler_tags: Vec<String>,
    /// The commands whose registration carried `getArgumentCompletions`.
    commands_with_completions: Vec<String>,
}

/// What one handler produced.
#[derive(Debug)]
struct OneAnswer {
    /// The handler's answer: `Ok(None)` when there is no handler at that index.
    ///
    /// `Ok(Some(Json::Null))` is a handler that returned `null`, which Pi treats as no opinion and the
    /// converter therefore collapses into `ExtensionReply::None`; the distinction stays here so the
    /// converter remains the one place that reads a reply.
    value: Result<Option<Json>, ExtensionError>,
    /// The event tags the extension has handlers for, re-read after the handler ran.
    handler_tags: Vec<String>,
}

/// Why a JavaScript extension could not be loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsLoadError {
    /// The file could not be read.
    Unreadable(String),
    /// The file has no default-exported factory.
    NoFactory {
        /// The path as the extension was named, which the message quotes.
        path: String,
    },
    /// The prelude or the module threw while loading.
    Load(String),
    /// The thread panicked before it could answer.
    Stopped(String),
}

impl std::fmt::Display for JsLoadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JsLoadError::Unreadable(message) => {
                write!(formatter, "the extension file could not be read: {message}")
            }
            JsLoadError::NoFactory { path } => write!(
                formatter,
                "Extension does not export a valid factory function: {path}"
            ),
            JsLoadError::Load(message) => {
                write!(formatter, "the extension failed to load: {message}")
            }
            JsLoadError::Stopped(message) => {
                write!(formatter, "the extension's thread stopped: {message}")
            }
        }
    }
}

impl std::error::Error for JsLoadError {}

/// The event tags the contract declares, as the prelude offers them through `api.events.all()`.
///
/// Derived from the enum rather than listed again: [`ExtensionEvent::tag`] is the single spelling, and
/// `EVENT_TAGS` is built from a sample of every variant in `tests/coding_agent_extension_contract.rs`.
/// The list here is what the prelude and the tests compare against, so a new variant must appear in
/// both, which is the point.
pub const EVENT_TAGS: &[&str] = &[
    "project_trust",
    "resources_discover",
    "mcp_servers_change",
    "session_start",
    "session_info_changed",
    "session_before_switch",
    "session_before_fork",
    "session_before_compact",
    "session_compact",
    "session_compact_failed",
    "session_shutdown",
    "session_before_tree",
    "session_tree",
    "context",
    "context_with_system",
    "cache_warming_decision",
    "before_provider_request",
    "before_provider_headers",
    "after_provider_response",
    "provider_stream_event",
    "before_agent_start",
    "agent_start",
    "agent_end",
    "agent_before_settle",
    "agent_settled",
    "turn_start",
    "turn_end",
    "message_start",
    "message_update",
    "message_end",
    "tool_execution_start",
    "tool_execution_update",
    "tool_execution_end",
    "model_select",
    "thinking_level_select",
    "user_bash",
    "input",
    "tool_call",
    "tool_result",
];

/// A JavaScript extension, as the dispatcher sees it.
///
/// Holds a channel, not a VM: the VM lives on its own thread because QuickJS values are `!Send`. This
/// type is `Send + Sync`, which is what [`crate::extensions::Extension`] requires.
pub struct JsExtension {
    name: String,
    path: String,
    host: std::sync::Arc<HostBridge>,
    requests: Sender<Request>,
    /// Joined on drop. `Option` so `stop` can take it without `Drop` having to handle a moved value.
    thread: Option<thread::JoinHandle<()>>,
    /// The event tags the extension had handlers for at load, and after each dispatch.
    ///
    /// Read through [`Self::has_handler`] as a fast path, and refreshed from the thread after every
    /// event, so the slow path runs only when a tag's answer may have changed.
    handler_tags: std::sync::Mutex<Vec<String>>,
}

impl JsExtension {
    /// Loads `source` as an extension named `name`, from `path`.
    ///
    /// `source` is either shape Pi accepts: a CommonJS module whose `module.exports` is the factory, or
    /// an ES module whose `export default` is, which `modules::to_common_js` rewrites into the first.
    /// Its own `import`s resolve through `__require`, against the built-in modules and the files beside
    /// it, so `path` is what a relative specifier is resolved against.
    ///
    /// # Errors
    ///
    /// [`JsLoadError`] when the source does not evaluate, does not export a factory, or the factory
    /// throws. A factory that throws is refused rather than half-registered, which is Pi's behaviour:
    /// an extension whose initialisation failed is reported and dropped.
    pub fn load(
        name: impl Into<String>,
        path: impl Into<String>,
        source: &str,
        host: std::sync::Arc<HostBridge>,
    ) -> Result<Self, JsLoadError> {
        let name = name.into();
        let path = path.into();
        let (requests, incoming) = channel::<Request>();
        let (ready_tx, ready_rx) = channel::<Result<LoadReport, JsLoadError>>();

        let thread_host = std::sync::Arc::clone(&host);
        let thread_source = source.to_owned();
        let extension_name = name.clone();
        let extension_path = path.clone();
        let thread = thread::Builder::new()
            .name(format!("pi-ext-{name}"))
            // A stack large enough for recursive JS calls that the engine itself permits.
            .stack_size(STACK_LIMIT * 2)
            .spawn(move || {
                run_vm(
                    extension_name,
                    extension_path,
                    thread_source,
                    thread_host,
                    incoming,
                    ready_tx,
                );
            })
            .map_err(|error| {
                JsLoadError::Load(format!("the extension thread could not start: {error}"))
            })?;

        // Loading is reported from the thread, so a factory that throws is a load failure rather than
        // a mysterious first-event failure. The message carries the handler tags the factory
        // registered, which is what `has_handler` answers from until the first dispatch.
        match ready_rx.recv() {
            Ok(Ok(report)) => {
                for command in &report.commands_with_completions {
                    let queue = requests.clone();
                    let key = command.clone();
                    let requested = command.clone();
                    let owner = path.clone();
                    super::completions::insert(
                        &owner,
                        &key,
                        std::sync::Arc::new(move |prefix: &str| {
                            completions_for(&queue, &requested, prefix)
                        }),
                    );
                }
                // The bus reaches this extension through the same queue its events use, so an emit
                // from another extension is delivered between dispatches rather than on the emitter's
                // thread.
                let queue = requests.clone();
                host.register_event_bus(
                    &path,
                    Box::new(move |channel, token, payload| {
                        let _ = queue.send(Request::EventBus {
                            channel: channel.to_owned(),
                            token,
                            payload: payload.to_owned(),
                        });
                    }),
                );
                // A provider registration's functions are handles onto this thread, which is what
                // lets the composer build a `Provider` from a registration it received as JSON.
                install_provider_members(&host, &path, &requests);
                // The same crossing for a virtual model's `route`, which is also a VM function:
                // the composer builds the catalog entry and this handle is its router.
                install_virtual_model_members(&host, &path, &requests);
                Ok(Self {
                    name,
                    path,
                    host,
                    requests,
                    thread: Some(thread),
                    handler_tags: std::sync::Mutex::new(report.handler_tags),
                })
            }
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err(JsLoadError::Stopped(
                    "the thread exited while loading".to_owned(),
                ))
            }
        }
    }

    /// The extension's name, which the host uses in diagnostics.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The file it was loaded from.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The registrations the extension reported, as `(kind, name)`.
    #[must_use]
    pub fn registrations(&self) -> Vec<(String, String)> {
        self.host.registrations()
    }

    /// The diagnostics raised while loading or dispatching.
    #[must_use]
    pub fn diagnostics(&self) -> Vec<crate::extensions::js::api::ApiDiagnostic> {
        self.host.diagnostics()
    }

    /// The `exec` commands the extension asked for, which the host runs.
    #[must_use]
    pub fn take_exec_requests(&self) -> Vec<String> {
        self.host.take_exec_requests()
    }

    /// The event tags the extension has at least one handler for, as of the last dispatch.
    ///
    /// Pi's `hasHandlers(tag)` is a lookup in the extension's handler table. The table lives on the
    /// extension's thread, so this is the host's copy: it is written at load and after every dispatch,
    /// which is the only thing that can change it for a script that registers handlers up front, and
    /// [`Self::refresh_handler_tags`] asks the thread when a caller needs the answer right now.
    #[must_use]
    pub fn handler_tags(&self) -> Vec<String> {
        self.handler_tags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Whether the extension has a handler for `tag`.
    #[must_use]
    pub fn has_handler(&self, tag: &str) -> bool {
        self.handler_tags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|existing| existing == tag)
    }

    /// Re-reads the handler table from the extension's thread.
    ///
    /// Blocks on the thread, which is why the dispatch path does not call it: `emit` already carries
    /// the tags back, so a caller that dispatched has a current answer. A host that has not dispatched
    /// yet - `hasHandlers` is asked before the first event of a turn - reads the load-time set, which
    /// is what Pi's table holds at that moment too.
    pub fn refresh_handler_tags(&self) {
        let (reply, answer) = channel();
        if self.requests.send(Request::HandlerTags { reply }).is_err() {
            return;
        }
        if let Ok(tags) = answer.recv() {
            *self
                .handler_tags
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = tags;
        }
    }

    /// Delivers one event and returns the replies it produced.
    ///
    /// A failure is the extension's, not the host's: it carries the name and the event so the caller
    /// can report it and keep dispatching to the other extensions, which is what Pi does with a
    /// throwing handler.
    pub async fn emit(&self, event: &ExtensionEvent) -> Result<Vec<Json>, ExtensionError> {
        let json = serde_json::to_string(&event.to_wire()).expect("a wire event serializes");
        let tag = event.tag().to_owned();
        let (reply, answer) = oneshot::channel();
        if self.requests.send(Request::Emit { json, reply }).is_err() {
            return Err(ExtensionError::new(
                self.name.clone(),
                tag,
                "the extension's thread is no longer running",
            ));
        }
        match answer.await {
            Ok(EmitAnswer { json, handler_tags }) => {
                // The tags are written before the reply is inspected, so a failed dispatch still
                // updates the host's view of the handler table.
                *self
                    .handler_tags
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = handler_tags;
                let json = json.map_err(|message| {
                    ExtensionError::new(self.name.clone(), event.tag(), message)
                })?;
                let values: Vec<Json> = serde_json::from_str(&json).map_err(|error| {
                    ExtensionError::new(
                        self.name.clone(),
                        event.tag(),
                        format!("the reply list was not JSON: {error}"),
                    )
                })?;
                // Each handler's reply is `{ ok, value }` or `{ ok: false, error }`. A failed handler is
                // Pi's "report and continue", so the first failure becomes the event's error while the
                // successful replies are still returned - the caller keeps the values it can use.
                let mut replies = Vec::new();
                let mut failure: Option<(String, Option<String>)> = None;
                for entry in values {
                    if entry.get("ok").and_then(Json::as_bool) == Some(true) {
                        replies.push(entry.get("value").cloned().unwrap_or(Json::Null));
                    } else if failure.is_none() {
                        // The first failure becomes the event's error. Pi keeps `err.message` and
                        // `err.stack` as two fields (`showExtensionError` draws the message row and
                        // the stack under it), so the stack travels beside the message rather than
                        // inside it.
                        let message = entry
                            .get("error")
                            .and_then(Json::as_str)
                            .unwrap_or("the handler threw");
                        let stack = entry.get("stack").and_then(Json::as_str);
                        log_stack(message, stack);
                        failure = Some((message.to_owned(), stack.map(str::to_owned)));
                    }
                }
                match failure {
                    Some((message, stack)) => {
                        Err(ExtensionError::new(self.name.clone(), event.tag(), message)
                            .with_path(self.path.clone())
                            .with_stack(stack))
                    }
                    None => Ok(replies),
                }
            }
            Err(_) => Err(ExtensionError::new(
                self.name.clone(),
                event.tag(),
                "the extension's thread exited before answering",
            )),
        }
    }

    /// Dispatches one event to a single handler position, for the events whose handlers edit.
    ///
    /// Pi's editing dispatches (`message_end`, `tool_result`, `context`, `input`, the boundary pair)
    /// rebuild the event between handlers, because one handler's answer is the next one's input. That
    /// is one dispatch per handler, which the prelude cannot do on its own: it runs the whole list for
    /// a tag. The host asks for the handler at `index` and iterates, so the running state stays here
    /// where the loops already are.
    ///
    /// `Ok(None)` means the extension has no handler at that index, which is how a caller learns the
    /// list is exhausted. `None` (the outer one) means the thread is gone.
    pub async fn emit_one(
        &self,
        event: &ExtensionEvent,
        index: usize,
    ) -> Option<Result<Option<Json>, ExtensionError>> {
        let json = serde_json::to_string(&event.to_wire()).expect("a wire event serializes");
        let (reply, answer) = oneshot::channel();
        if self
            .requests
            .send(Request::EmitOne { json, index, reply })
            .is_err()
        {
            return Some(Err(ExtensionError::new(
                self.name.clone(),
                event.tag(),
                "the extension's thread is no longer running",
            )));
        }
        let answer = answer.await.ok()?;
        *self
            .handler_tags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = answer.handler_tags;
        Some(answer.value)
    }

    /// Calls one of the extension's registered tools.
    ///
    /// This is the path a host that exposes an extension's tools takes: the definition's `execute` is a
    /// function the extension's thread holds, so the call is a message to that thread and the answer is
    /// what the tool returned. A tool that throws is reported as the call's failure, which is how Pi
    /// reports a rejected `execute`.
    pub async fn call_tool(&self, tool: &str, params: &Json) -> Result<Json, ExtensionError> {
        let (reply, answer) = oneshot::channel();
        if self
            .requests
            .send(Request::CallTool {
                name: tool.to_owned(),
                params: params.to_string(),
                reply,
            })
            .is_err()
        {
            return Err(ExtensionError::new(
                self.name.clone(),
                tool,
                "the extension's thread is no longer running",
            ));
        }
        match answer.await {
            Ok(result) => {
                result.map_err(|message| ExtensionError::new(self.name.clone(), tool, message))
            }
            Err(_) => Err(ExtensionError::new(
                self.name.clone(),
                tool,
                "the extension's thread exited before answering",
            )),
        }
    }

    /// Runs one of the extension's registered commands.
    ///
    /// The answer is the handler's return value, which is usually nothing: a command reports through
    /// `ctx.ui.notify`, and [`crate::extensions::js::api::HostBridge::notifications`] is where that
    /// lands.
    pub async fn call_command(&self, name: &str, args: &str) -> Result<Json, ExtensionError> {
        let (reply, answer) = oneshot::channel();
        if self
            .requests
            .send(Request::CallCommand {
                name: name.to_owned(),
                args: args.to_owned(),
                reply,
            })
            .is_err()
        {
            return Err(ExtensionError::new(
                self.name.clone(),
                name,
                "the extension's thread is no longer running",
            ));
        }
        match answer.await {
            Ok(result) => {
                result.map_err(|message| ExtensionError::new(self.name.clone(), name, message))
            }
            Err(_) => Err(ExtensionError::new(
                self.name.clone(),
                name,
                "the extension's thread exited before answering",
            )),
        }
    }

    /// Runs the renderer this extension registered for `kind`/`name` and answers its component tree.
    ///
    /// This is the host-side half of the extension-renderer bridge - the single call site the
    /// interactive mode needs to draw a custom message, entry or tool row the way its extension
    /// designed it. `kind` is `"message"`, `"entry"` or `"tool"`, which is the table Pi's
    /// `registerMessageRenderer`/`registerEntryRenderer`/`registerToolRenderer` write into.
    ///
    /// `payload` is the message/entry object the original passes as the renderer's first argument.
    /// `options` is a JSON object: `expanded` (boolean), `outputPad` (number), and `width` (number) -
    /// the width the row will be drawn at, which the few components the host must flatten are rendered
    /// at. The key hints (`keyText`/`keyHint`) are added by the prelude, as the original adds them.
    ///
    /// Answers:
    ///
    ///   * `Ok(Some(tree))` - the renderer produced a component, serialized as the tree
    ///     `components::extension_render_tree::component_from_render_tree` turns into `pi_tui`
    ///     components. The tree is the *shape* of the component (text with its padding, boxes,
    ///     containers, spacers), not its painted lines.
    ///   * `Ok(None)` - no renderer of that name, or the renderer returned `undefined`, or it threw.
    ///     All three mean "no opinion": draw the default row, which is exactly what Pi's
    ///     `CustomMessageComponent` does. A thrown renderer's message is recorded as a diagnostic.
    ///   * `Err` - the extension's thread is gone; the caller should draw the default row too.
    ///
    /// Blocking, because the interactive mode's render path is synchronous: it posts
    /// [`Request::UiRender`] and waits. It must not be called *from* the extension's own thread (a
    /// handler asking for a render of itself would wait on itself); nothing in this build does.
    pub fn render_ui(
        &self,
        kind: &str,
        name: &str,
        payload: &Json,
        options: &Json,
    ) -> Result<Option<Json>, String> {
        let (reply, answer) = std::sync::mpsc::channel();
        if self
            .requests
            .send(Request::UiRender {
                kind: kind.to_owned(),
                name: name.to_owned(),
                payload: payload.to_string(),
                options: options.to_string(),
                reply,
            })
            .is_err()
        {
            return Err("the extension's thread is no longer running".to_owned());
        }
        answer
            .recv()
            .map_err(|_| "the extension's thread stopped without answering".to_owned())?
    }

    /// Delivers one key sequence to the custom component of `kind`, `__runInput`.
    ///
    /// A custom editor's `handleInput` decides what a keystroke means; the host's input path is
    /// synchronous, so this blocks on the extension's thread. Answers the component's
    /// `{ handled, text }`, or `None` when no component of that kind is installed - in which case the
    /// host keeps the built-in editor.
    pub fn input_ui(&self, kind: &str, input: &str) -> Result<Option<Json>, String> {
        let (reply, answer) = std::sync::mpsc::channel();
        if self
            .requests
            .send(Request::UiInput {
                kind: kind.to_owned(),
                input: input.to_owned(),
                reply,
            })
            .is_err()
        {
            return Err("the extension's thread is no longer running".to_owned());
        }
        answer
            .recv()
            .map_err(|_| "the extension's thread stopped without answering".to_owned())?
    }

    /// `command`'s argument completions for `prefix`, as the command registered them.
    ///
    /// Blocking, because the palette asks while the render thread is building a frame; the answer is
    /// the extension's own function, or `None` when it has no completer or the call failed. The
    /// prelude normalises the three shapes Pi accepts (an array, `null`, a promise) before this sees
    /// them.
    pub fn argument_completions(
        &self,
        command: &str,
        prefix: &str,
    ) -> Result<Option<Json>, String> {
        let (reply, answer) = std::sync::mpsc::channel();
        if self
            .requests
            .send(Request::ArgumentCompletions {
                command: command.to_owned(),
                prefix: prefix.to_owned(),
                reply,
            })
            .is_err()
        {
            return Err("the extension's thread is no longer running".to_owned());
        }
        answer
            .recv()
            .map_err(|_| "the extension's thread stopped without answering".to_owned())?
    }

    /// The types this extension has a renderer for, in the kind `"message"`, `"entry"` or `"tool"`.
    ///
    /// Lets a host skip asking for a row it knows will answer `None`. Read on the extension's thread
    /// because the registration table lives in the VM; a registration added by a handler is visible
    /// here immediately.
    pub fn renderer_types(&self, kind: &str) -> Vec<String> {
        let (reply, answer) = std::sync::mpsc::channel();
        if self
            .requests
            .send(Request::RendererTypes {
                kind: kind.to_owned(),
                reply,
            })
            .is_err()
        {
            return Vec::new();
        }
        answer.recv().unwrap_or_default()
    }

    /// Stops the thread, waiting for it to finish.
    pub fn stop(&mut self) {
        let _ = self.requests.send(Request::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // The provider handles onto this thread are dead now; dropping them is what stops a
        // provider the extension registered from being composed against after a reload.
        self.host.clear_provider_members(&self.path);
        // A virtual model's router is a handle onto the same thread, so it dies with it.
        crate::extensions::js::provider_bridge::clear_virtual_routes(&self.path);
        // And its path watchers: their poll threads would otherwise keep reporting into a VM that
        // will never drain the events again.
        self.host.clear_watches(&self.path);
        // Its command completers close over the request sender of the thread that just stopped.
        super::completions::remove_owner(&self.path);
    }
}

impl Drop for JsExtension {
    fn drop(&mut self) {
        self.stop();
    }
}

impl std::fmt::Debug for JsExtension {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JsExtension")
            .field("name", &self.name)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// One handle per virtual model `route`, onto the VM that declared it.
///
/// The definition crosses as JSON with the function replaced by a marker, so the host can build the
/// catalog entry but not the router. The router is this closure: it posts a call to the extension's
/// thread and waits for the `ModelRoute` the script answered, which is the same seam a provider's
/// `streamSimple` uses.
fn install_virtual_model_members(
    host: &std::sync::Arc<HostBridge>,
    path: &str,
    requests: &Sender<Request>,
) {
    for definition in host.virtual_model_registrations() {
        let Ok(config) = pi_ai_core::json::JsonValue::parse(&definition) else {
            continue;
        };
        let (Some(provider), Some(id)) = (
            config.get("provider").and_then(|value| value.as_str()),
            config.get("id").and_then(|value| value.as_str()),
        ) else {
            // `registerVirtualModel` without the pair is refused when the definition is installed;
            // there is nothing to build a key from here.
            continue;
        };
        // The key the prelude stores the definition under, and the one the host calls back with.
        let key = format!("{provider}/{id}");
        let sender = requests.clone();
        let extension = path.to_owned();
        let transport: crate::extensions::js::provider_bridge::MemberTransport =
            std::sync::Arc::new(move |owner: &str, member: &str, arguments: &str| {
                let (reply, answer) = channel();
                sender
                    .send(Request::CallProvider {
                        provider: owner.to_owned(),
                        member: member.to_owned(),
                        arguments: arguments.to_owned(),
                        reply,
                    })
                    .map_err(|_| format!("the extension at {extension} is no longer running"))?;
                let answer = answer.recv().map_err(|_| {
                    format!("the extension at {extension} exited before answering")
                })??;
                serde_json::to_string(&answer).map_err(|error| {
                    format!(
                        "a virtual model router of the extension at {extension} answered \
                         something that was not serialisable: {error}"
                    )
                })
            });
        let handle = crate::extensions::js::provider_bridge::handle_for(
            path.to_owned(),
            key.clone(),
            crate::extensions::js::provider_bridge::VIRTUAL_ROUTE.to_owned(),
            transport,
        );
        crate::extensions::js::provider_bridge::register_virtual_route(path, provider, id, handle);
    }
}

/// One call into the VM's provider surface.
///
/// The handles are built here rather than in the prelude because they need this extension's request
/// channel: a handle is a blocking closure that posts [`Request::CallProvider`] and waits, which is
/// the same shape as [`JsExtension::call_tool`] - and the same shape
/// [`crate::extensions::js::provider_bridge::ProviderExtension`] installs in its own VM.
fn install_provider_members(
    host: &std::sync::Arc<HostBridge>,
    path: &str,
    requests: &Sender<Request>,
) {
    for registration in host.provider_registrations() {
        let Ok(config) = pi_ai_core::json::JsonValue::parse(&registration.config) else {
            // A registration this bridge cannot read is one `bindCore` will report when it parses
            // the queue; there is nothing to bridge for it here.
            continue;
        };
        for member in crate::extensions::js::provider_bridge::declared_functions(&config) {
            // A marker under an array (`models[3].something`) has no resolvable member path, and no
            // provider member the composer looks up lives there.
            if member.contains('[') {
                continue;
            }
            let sender = requests.clone();
            let extension = path.to_owned();
            let transport: crate::extensions::js::provider_bridge::MemberTransport =
                std::sync::Arc::new(move |provider: &str, member: &str, arguments: &str| {
                    let (reply, answer) = channel();
                    sender
                        .send(Request::CallProvider {
                            provider: provider.to_owned(),
                            member: member.to_owned(),
                            arguments: arguments.to_owned(),
                            reply,
                        })
                        .map_err(|_| {
                            format!("the extension at {extension} is no longer running")
                        })?;
                    let answer = answer.recv().map_err(|_| {
                        format!("the extension at {extension} exited before answering")
                    })??;
                    serde_json::to_string(&answer).map_err(|error| {
                        format!(
                            "a provider member of the extension at {extension} answered \
                             something that was not serialisable: {error}"
                        )
                    })
                });
            let handle = crate::extensions::js::provider_bridge::handle_for(
                path.to_owned(),
                registration.name.clone(),
                member.clone(),
                transport,
            );
            host.register_provider_member(path, &registration.name, &member, handle);
            // A stream member also gets an incremental route: the member's stream is drained event
            // by event as it is produced, not awaited and answered as one list. The other members
            // (an OAuth callback, a classifier) keep the one-answer handle.
            if member == crate::extensions::js::provider_bridge::STREAM_SIMPLE
                || member == crate::extensions::js::provider_bridge::STREAM
            {
                let sender = requests.clone();
                let extension = path.to_owned();
                let provider = registration.name.clone();
                let member_path = member.clone();
                let streamer: crate::extensions::js::provider_bridge::ProviderStreamer =
                    std::sync::Arc::new(move |arguments, on_event| {
                        let (reply, answer) = channel();
                        let (events, incoming) = channel::<String>();
                        sender
                            .send(Request::CallProviderStream {
                                provider: provider.clone(),
                                member: member_path.clone(),
                                arguments: arguments.to_json_text(),
                                events,
                                reply,
                            })
                            .map_err(|_| {
                                format!("the extension at {extension} is no longer running")
                            })?;
                        // Each event crosses as the extension's own stream yields it, so this loop
                        // fills the host stream while `__callProviderStream` is still running.
                        for text in incoming {
                            if let Ok(event) = serde_json::from_str::<Json>(&text) {
                                on_event(pi_ai_core::json::JsonValue::from(event));
                            }
                        }
                        let outcome = answer.recv().map_err(|_| {
                            format!(
                                "the extension at {extension} exited before finishing its stream"
                            )
                        })?;
                        outcome
                    });
                host.register_provider_streamer(path, &registration.name, &member, streamer);
            }
        }
    }
}

/// The extension's thread body: build the VM, load the module, then answer requests until shutdown.
fn run_vm(
    name: String,
    path: String,
    source: String,
    host: std::sync::Arc<HostBridge>,
    incoming: Receiver<Request>,
    ready: Sender<Result<LoadReport, JsLoadError>>,
) {
    let runtime = match Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ready.send(Err(JsLoadError::Load(format!(
                "the QuickJS runtime could not start: {error}"
            ))));
            return;
        }
    };
    runtime.set_memory_limit(MEMORY_LIMIT);
    runtime.set_max_stack_size(STACK_LIMIT);
    // The module loader, before anything is declared: `import` is answered here, and QuickJS asks for
    // it while linking the extension rather than while evaluating [`load_module`]'s `declare` call.
    runtime.set_loader(ExtensionModules, ExtensionModules);

    let context = match Context::full(&runtime) {
        Ok(context) => context,
        Err(error) => {
            let _ = ready.send(Err(JsLoadError::Load(format!(
                "the QuickJS context could not start: {error}"
            ))));
            return;
        }
    };

    // Loading runs inside one `with`, so the values it creates stay on this thread.
    match context.with(|ctx| load_module(&ctx, &name, &path, &source, &host)) {
        Ok(tags) => {
            let _ = ready.send(Ok(tags));
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    }

    // Dispatch loop: one event at a time, each in its own `with` so no borrow crosses a reply.
    //
    // The receive is timed rather than blocking because the extension must also make progress while
    // no request is in flight: `fs.watch` and a timer are how `pi-subagents` delivers a background
    // result, and an idle VM would otherwise hold that event until the user sent another message.
    // `__pumpIdle` is the pump round that never sleeps for a distant timer, so it cannot delay a
    // request or a shutdown.
    // The pump can reach this channel while a provider stream is in flight (see `REQUEST_SOURCE`).
    let incoming = Rc::new(incoming);
    REQUEST_SOURCE.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&incoming)));
    EXTENSION_IDENTITY.with(|slot| *slot.borrow_mut() = Some((name.clone(), path.clone())));
    loop {
        let request = match REQUEST_BACKLOG.with(|backlog| backlog.borrow_mut().pop_front()) {
            Some(request) => request,
            None => match incoming.recv_timeout(std::time::Duration::from_millis(50)) {
                Ok(request) => request,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    let _ = context.with(|ctx| idle_pump(&ctx));
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            },
        };
        match request {
            Request::Emit { json, reply } => {
                let answer = context.with(|ctx| serve_emit(&ctx, &json));
                // A dropped receiver means the caller went away mid-event; nothing to answer, and the
                // thread keeps serving, because a cancelled caller must not kill its extension.
                let _ = reply.send(answer);
            }
            Request::EmitOne { json, index, reply } => {
                let answer = context.with(|ctx| emit_one(&ctx, &json, index));
                let handler_tags = context.with(|ctx| handler_tags(&ctx));
                let tag = serde_json::from_str::<Json>(&json)
                    .ok()
                    .and_then(|event| event.get("type").and_then(Json::as_str).map(str::to_owned))
                    .unwrap_or_default();
                let value = answer.map_err(|failure| {
                    ExtensionError::new(&name, tag, failure.message)
                        .with_path(path.clone())
                        .with_stack(failure.stack)
                });
                let _ = reply.send(OneAnswer {
                    value,
                    handler_tags,
                });
            }
            Request::EventBus {
                channel,
                token,
                payload,
            } => {
                // A bus message is delivered to the prelude's handler table, not answered: an emit
                // does not wait for its subscribers, which is what the original's `EventEmitter`
                // does too.
                let _ = context.with(|ctx| {
                    let deliver: Function<'_> = ctx.globals().get("__eventBusDeliver")?;
                    deliver.call::<_, ()>((channel, token, payload))
                });
            }
            Request::HandlerTags { reply } => {
                let _ = reply.send(context.with(|ctx| handler_tags(&ctx)));
            }
            Request::CallTool {
                name,
                params,
                reply,
            } => {
                let _ = reply.send(context.with(|ctx| invoke(&ctx, "__callTool", (name, params))));
            }
            Request::CallProvider {
                provider,
                member,
                arguments,
                reply,
            } => {
                let answer =
                    context.with(|ctx| call_provider(&ctx, &provider, &member, &arguments));
                let _ = reply.send(answer);
            }
            Request::CallProviderStream {
                provider,
                member,
                arguments,
                events,
                reply,
            } => {
                // The sink the caller's reader already holds; the prelude writes each event into
                // it as the extension's own stream yields it.
                let token = host.open_provider_stream(events);
                let answer = context
                    .with(|ctx| call_provider_stream(&ctx, &provider, &member, &arguments, token));
                // Dropping the sink ends the reader's loop; it then takes the reply.
                host.close_provider_stream(token);
                let _ = reply.send(answer);
            }
            Request::CallCommand { name, args, reply } => {
                let _ = reply.send(context.with(|ctx| invoke(&ctx, "__callCommand", (name, args))));
            }
            Request::ArgumentCompletions {
                command,
                prefix,
                reply,
            } => {
                let _ = reply.send(context.with(|ctx| {
                    invoke(&ctx, "__argumentCompletions", (command, prefix))
                        .map(|value| (value != Json::Null).then_some(value))
                }));
            }
            Request::UiRender {
                kind,
                name,
                payload,
                options,
                reply,
            } => {
                let answer =
                    context.with(|ctx| renderer_answer(&ctx, &kind, &name, &payload, &options));
                let result = match answer {
                    Ok(value) => {
                        // A renderer that threw, or answered nothing, is the default row. The reason
                        // is recorded so a broken renderer is visible in the diagnostics rather than
                        // silently drawing generic text.
                        if let Some(error) = value.get("error").and_then(Json::as_str) {
                            host.push_diagnostic(ApiDiagnostic {
                                extension: name.clone(),
                                member: format!("{kind} renderer"),
                                reason: error.to_owned(),
                            });
                        }
                        Ok(value.get("tree").filter(|tree| tree.is_object()).cloned())
                    }
                    Err(message) => Err(message),
                };
                let _ = reply.send(result);
            }
            Request::UiInput { kind, input, reply } => {
                let answer = context.with(|ctx| input_answer(&ctx, &kind, &input));
                let result = match answer {
                    Ok(value) => {
                        if let Some(error) = value.get("error").and_then(Json::as_str) {
                            host.push_diagnostic(ApiDiagnostic {
                                extension: kind.clone(),
                                member: format!("{kind} component"),
                                reason: error.to_owned(),
                            });
                        }
                        if value.get("none").and_then(Json::as_bool).unwrap_or(false) {
                            Ok(None)
                        } else {
                            Ok(Some(value))
                        }
                    }
                    Err(message) => Err(message),
                };
                let _ = reply.send(result);
            }
            Request::RendererTypes { kind, reply } => {
                let types = context.with(|ctx| renderer_types(&ctx, &kind));
                let _ = reply.send(types);
            }
            Request::Shutdown => break,
        }
    }
    REQUEST_SOURCE.with(|slot| {
        slot.borrow_mut().take();
    });
    EXTENSION_IDENTITY.with(|slot| {
        slot.borrow_mut().take();
    });
}

/// Installs the host, the prelude and the module surface, then evaluates the module and calls its
/// factory.
fn load_module(
    ctx: &Ctx<'_>,
    name: &str,
    path: &str,
    source: &str,
    host: &std::sync::Arc<HostBridge>,
) -> Result<LoadReport, JsLoadError> {
    host.install(ctx.clone(), path).map_err(|error| {
        JsLoadError::Load(format!("the host bridge could not be installed: {error}"))
    })?;

    ctx.eval_with_options::<(), _>(PRELUDE_SOURCE, EvalOptions::default())
        .map_err(|error| {
            JsLoadError::Load(format!(
                "the extension prelude failed: {}",
                describe(ctx, error)
            ))
        })?;

    // The module surface, after the prelude because it reads the same `__host`: `__require`, the
    // built-in modules an extension imports, and the Node globals they need.
    ctx.eval_with_options::<(), _>(modules::MODULE_SOURCE, EvalOptions::default())
        .map_err(|error| {
            JsLoadError::Load(format!(
                "the module surface failed: {}",
                describe(ctx, error)
            ))
        })?;
    // The extra virtual modules, each registering itself into the same table. They are separate
    // files because each is a package surface rather than a Node built-in: a failure names the file
    // so `virtual/pi-tui.js` cannot be mistaken for `modules.js` when one of them breaks.
    for (file, source) in modules::EXTRA_SOURCES {
        ctx.eval_with_options::<(), _>(*source, EvalOptions::default())
            .map_err(|error| {
                JsLoadError::Load(format!(
                    "the module surface failed in {file}: {}",
                    describe(ctx, error)
                ))
            })?;
    }

    // An ES module is compiled and linked by QuickJS itself, with `import` answered by the runtime's
    // loader; a CommonJS extension has no module statements and keeps the wrapper `modules.js`
    // installs. [`is_es_module`] is the one place the two are told apart.
    let exported = if is_es_module(source) {
        evaluate_es_module(ctx, path, source)?
    } else {
        evaluate_common_js(ctx, path, source)?
    };
    let factory = factory_of(exported).ok_or_else(|| JsLoadError::NoFactory {
        path: path.to_owned(),
    })?;

    // The context object Pi hands every handler, built before the factory so the factory can read it.
    let make_context: Function<'_> = ctx.globals().get("__makeContext").map_err(|error| {
        JsLoadError::Load(format!("the prelude's context builder is missing: {error}"))
    })?;
    let context_object: Value<'_> = make_context.call(()).map_err(|error| {
        JsLoadError::Load(format!(
            "the context could not be built: {}",
            describe(ctx, error)
        ))
    })?;

    // The factory receives the api. Pi's is `(api)`; the context is available to handlers through the
    // prelude's global, which is where Pi keeps it too.
    let _ = context_object;
    let api: Value<'_> = ctx
        .globals()
        .get("__api")
        .map_err(|error| JsLoadError::Load(format!("the prelude's api is missing: {error}")))?;
    let returned: Value<'_> = factory.call::<_, Value<'_>>((api,)).map_err(|error| {
        JsLoadError::Load(format!(
            "the extension factory threw: {}",
            describe_for(name, ctx, error)
        ))
    })?;
    // Pi's `ExtensionFactory` may be async, and a shipped package extension registers its provider
    // only after an `await`: `pi-commandcode-provider` reads its model cache and then calls
    // `api.registerProvider`. Dropping the returned promise would lose exactly that registration, so
    // load is not finished until the factory's own promise is - the same job-queue drain an async
    // handler gets.
    if let Some(promise) = returned.clone().into_promise() {
        settle_promise(ctx, &promise).map_err(|message| {
            JsLoadError::Load(format!("the extension factory did not finish: {message}"))
        })?;
    }
    Ok(LoadReport {
        handler_tags: handler_tags(ctx),
        commands_with_completions: command_completer_names(ctx)?,
    })
}

/// The commands whose registration carried `getArgumentCompletions`, from the prelude's own table.
fn command_completer_names(ctx: &Ctx<'_>) -> Result<Vec<String>, JsLoadError> {
    let answer = invoke(
        ctx,
        "__commandCompleterNames",
        (String::new(), String::new()),
    )
    .map_err(JsLoadError::Load)?;
    Ok(answer
        .as_array()
        .map(|names| {
            names
                .iter()
                .filter_map(|name| name.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default())
}

/// The exported factory of a loaded module.
///
/// A CommonJS module exports it directly; an ES module's `export default` reaches here as the `default`
/// member of the module namespace. Both spellings are one module shape to the loader.
fn factory_of(exports: Value<'_>) -> Option<Function<'_>> {
    if let Some(function) = exports.clone().into_function() {
        return Some(function);
    }
    let object = exports.into_object()?;
    object.get::<_, Value<'_>>("default").ok()?.into_function()
}

/// Evaluates an ES module and answers its namespace.
///
/// The module is declared under its own file URL, which is what `import.meta.url` reports, and
/// evaluated through the runtime's loader: static imports link against
/// [`crate::extensions::js::module_loader`], `import()` runs later against the same loader, and a
/// top-level `await` is settled by [`settle_promise`] draining the job queue.
fn evaluate_es_module<'js>(
    ctx: &Ctx<'js>,
    path: &str,
    source: &str,
) -> Result<Value<'js>, JsLoadError> {
    let name = crate::extensions::js::module_loader::file_name(std::path::Path::new(path));
    let module = Module::declare(ctx.clone(), name, source).map_err(|error| {
        JsLoadError::Load(format!(
            "the extension's module statements: {}",
            describe(ctx, error)
        ))
    })?;
    crate::extensions::js::module_loader::set_import_meta(&module, true)
        .map_err(|error| JsLoadError::Load(format!("the extension's import.meta: {error}")))?;
    let (module, promise) = module.eval().map_err(|error| {
        JsLoadError::Load(format!(
            "the extension could not be evaluated: {}",
            describe(ctx, error)
        ))
    })?;
    settle_promise(ctx, &promise)
        .map_err(|error| JsLoadError::Load(format!("the extension module failed: {error}")))?;
    let namespace = module.namespace().map_err(|error| {
        JsLoadError::Load(format!(
            "the extension's exports could not be read: {}",
            describe(ctx, error)
        ))
    })?;
    Ok(namespace.into_value())
}

/// Evaluates a CommonJS extension through the wrapper `modules.js` installs.
///
/// `module.exports` is the factory, which is what Pi's `.js` extensions in a user's agent directory
/// are written as. The `import`/`export` statements, if any, are rewritten into that shape first; a
/// module with any of them takes [`evaluate_es_module`] instead.
fn evaluate_common_js<'js>(
    ctx: &Ctx<'js>,
    path: &str,
    source: &str,
) -> Result<Value<'js>, JsLoadError> {
    let source = modules::to_common_js(source).map_err(|error| {
        JsLoadError::Load(format!("the extension's module statements: {error}"))
    })?;
    let run: Function<'_> = ctx.globals().get("__runModule").map_err(|error| {
        JsLoadError::Load(format!("the module surface has no __runModule: {error}"))
    })?;
    run.call::<_, Value<'js>>((path.to_owned(), source))
        .map_err(|error| {
            JsLoadError::Load(format!(
                "the extension source failed: {}",
                describe(ctx, error)
            ))
        })
}

/// The event tags the extension has at least one handler for.
///
/// Read from the prelude's handler table, which is the only copy: a handler may register another
/// handler for a different tag, so the host cannot infer this from the load-time registration.
fn handler_tags(ctx: &Ctx<'_>) -> Vec<String> {
    let Ok(query) = ctx.globals().get::<_, Function<'_>>("__handlerTags") else {
        return Vec::new();
    };
    let result: Result<Value<'_>, _> = query.call(());
    let Ok(result) = result else {
        return Vec::new();
    };
    let text = result
        .into_string()
        .and_then(|string| string.to_string().ok())
        .unwrap_or_default();
    serde_json::from_str::<Vec<String>>(&text).unwrap_or_default()
}

/// One handler's failure, as the prelude reported it.
///
/// The message is Pi's `err.message`, the stack its `err.stack`. They travel together out of the VM
/// because the interactive mode draws the message row and the stack underneath it
/// (`showExtensionError`), while a log line still prints one sentence.
struct HandlerFailure {
    /// `err.message`.
    message: String,
    /// `err.stack`, when the handler threw an `Error`.
    stack: Option<String>,
}

impl From<String> for HandlerFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            stack: None,
        }
    }
}

/// Delivers one event to the handler at `index`, for the events whose handlers edit.
///
/// `Ok(None)` when the extension has no handler at that index, which is how the caller learns the list
/// is exhausted. `Ok(Some(value))` is the handler's answer, `null` included: Pi treats a `null` reply
/// and a missing one the same way, and the converter is the one place that decides that.
fn emit_one(ctx: &Ctx<'_>, json: &str, index: usize) -> Result<Option<Json>, HandlerFailure> {
    let emit: Function<'_> = ctx
        .globals()
        .get("__emitOne")
        .map_err(|error| format!("the prelude's __emitOne is missing: {error}"))?;
    let result: Value<'_> = emit
        .call((json.to_owned(), index))
        .map_err(|error| describe(ctx, error))?;
    // The handler's answer is a promise, because `__emitOne` awaits it; no handler at all is answered
    // with the string `"null"` before any promise is made.
    let text = match result.clone().into_promise() {
        Some(promise) => drive_promise(ctx, promise)?,
        None => result
            .into_string()
            .and_then(|string| string.to_string().ok())
            .ok_or_else(|| "__emitOne did not return a promise or a string".to_owned())?,
    };
    if text == "null" {
        return Ok(None);
    }
    let entry: Json =
        serde_json::from_str(&text).map_err(|error| format!("the reply was not JSON: {error}"))?;
    if entry.get("ok").and_then(Json::as_bool) == Some(true) {
        Ok(Some(entry.get("value").cloned().unwrap_or(Json::Null)))
    } else {
        let message = entry
            .get("error")
            .and_then(Json::as_str)
            .unwrap_or("the handler threw");
        let stack = entry.get("stack").and_then(Json::as_str);
        log_stack(message, stack);
        Err(HandlerFailure {
            message: message.to_owned(),
            stack: stack.map(str::to_owned),
        })
    }
}

/// Writes a handler's stack to the extension log, and answers the bare message.
///
/// The recorded error is the original's `err.message`: the runner compares equal to Pi's report only
/// when the stack is not folded into it. The stack is not lost - it goes to stderr, which is this
/// build's extension log, where it names the line a message alone cannot.
fn log_stack(message: &str, stack: Option<&str>) {
    if let Some(stack) = stack
        && !stack.is_empty()
    {
        eprintln!("{message}\n{stack}");
    }
}

/// Runs a renderer the extension registered and answers the tree it produced, as JSON.
///
/// `kind` is `"message"`, `"entry"` or `"tool"`; `payload` is the message/entry/tool object the
/// original passes the renderer; `options` is a JSON object carrying `expanded`, `outputPad` and the
/// `width` a flattened component is rendered at. The answer is the prelude's own object:
///
///   * `{ "tree": { … } }` - the component, recorded by `pi_tui.js`.
///   * `{ "none": true }` - the renderer returned `undefined` or threw (with `error`/`stack` when it
///     threw, and `missing: true` when there is no renderer of that name).
///
/// Both `__host.uiRender` (inside the VM) and [`Request::UiRender`] (from the host) reach this, so the
/// two ways in run the same JavaScript entry point and cannot answer differently.
/// Runs the prelude's `__runInput`: one key sequence to the component of `kind`.
pub(crate) fn input_answer(ctx: &Ctx<'_>, kind: &str, input: &str) -> Result<Json, String> {
    let run: Function<'_> = ctx
        .globals()
        .get("__runInput")
        .map_err(|error| format!("the prelude's __runInput is missing: {error}"))?;
    let answer: Value<'_> = run
        .call((kind.to_owned(), input.to_owned()))
        .map_err(|error| describe(ctx, error))?;
    let Some(text) = answer.into_string() else {
        return Err("__runInput did not answer text".to_owned());
    };
    let text = text
        .to_string()
        .map_err(|error| format!("__runInput answered unreadable text: {error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("__runInput answered bad JSON: {error}"))
}

pub(crate) fn renderer_answer(
    ctx: &Ctx<'_>,
    kind: &str,
    name: &str,
    payload: &str,
    options: &str,
) -> Result<Json, String> {
    let run: Function<'_> = ctx
        .globals()
        .get("__runRenderer")
        .map_err(|error| format!("the prelude's __runRenderer is missing: {error}"))?;
    let answer: Value<'_> = run
        .call((
            kind.to_owned(),
            name.to_owned(),
            payload.to_owned(),
            options.to_owned(),
        ))
        .map_err(|error| describe(ctx, error))?;
    let text = answer
        .into_string()
        .and_then(|string| string.to_string().ok())
        .ok_or_else(|| "__runRenderer did not answer text".to_owned())?;
    serde_json::from_str(&text).map_err(|error| format!("a renderer answer was not JSON: {error}"))
}

/// The types this extension has a renderer for, in one kind.
///
/// An unknown kind and an extension with no renderers both answer an empty list, so a caller can use
/// this without first having to know whether a table exists.
fn renderer_types(ctx: &Ctx<'_>, kind: &str) -> Vec<String> {
    let Ok(query) = ctx.globals().get::<_, Function<'_>>("__rendererTypes") else {
        return Vec::new();
    };
    let Ok(result) = query.call::<_, Value<'_>>((kind.to_owned(),)) else {
        return Vec::new();
    };
    let text = result
        .into_string()
        .and_then(|string| string.to_string().ok())
        .unwrap_or_default();
    serde_json::from_str::<Vec<String>>(&text).unwrap_or_default()
}

/// Calls a prelude entry point that answers an `{ ok, value }` or `{ ok: false, error }` envelope.
///
/// The two entry points it serves are a registered tool's `execute` and a command's `handler`: both are
/// functions the extension's thread owns, and both may be `async`.
/// One command's completions, across the request queue.
///
/// The palette's completer is synchronous, so this posts [`Request::ArgumentCompletions`] and waits.
/// `None` is every shape that means "nothing to offer": no completer, a completer that answered
/// `null`, a call that threw, or a thread that is gone. The original's editor treats all of them the
/// same way, which is why one `Option` carries them.
fn completions_for(
    queue: &Sender<Request>,
    command: &str,
    prefix: &str,
) -> Option<Vec<AutocompleteItem>> {
    let (reply, answer) = std::sync::mpsc::channel();
    queue
        .send(Request::ArgumentCompletions {
            command: command.to_owned(),
            prefix: prefix.to_owned(),
            reply,
        })
        .ok()?;
    let value = answer.recv().ok()?.ok()??;
    let items = value.as_array()?;
    Some(
        items
            .iter()
            .filter_map(|item| {
                let object = item.as_object()?;
                let value = object.get("value")?.as_str()?.to_owned();
                let label = object
                    .get("label")
                    .and_then(Json::as_str)
                    .unwrap_or(&value)
                    .to_owned();
                Some(AutocompleteItem {
                    value,
                    label,
                    description: object
                        .get("description")
                        .and_then(Json::as_str)
                        .map(str::to_owned),
                })
            })
            .collect(),
    )
}

fn invoke(ctx: &Ctx<'_>, function: &str, arguments: (String, String)) -> Result<Json, String> {
    let call: Function<'_> = ctx
        .globals()
        .get(function)
        .map_err(|error| format!("the prelude's {function} is missing: {error}"))?;
    let result: Value<'_> = call.call(arguments).map_err(|error| describe(ctx, error))?;
    let text = match result.clone().into_promise() {
        Some(promise) => drive_promise(ctx, promise)?,
        None => result
            .into_string()
            .and_then(|string| string.to_string().ok())
            .ok_or_else(|| format!("{function} did not return a promise or a string"))?,
    };
    let entry: Json =
        serde_json::from_str(&text).map_err(|error| format!("the answer was not JSON: {error}"))?;
    if entry.get("ok").and_then(Json::as_bool) == Some(true) {
        Ok(entry.get("value").cloned().unwrap_or(Json::Null))
    } else {
        Err(entry
            .get("error")
            .and_then(Json::as_str)
            .unwrap_or("the call threw")
            .to_owned())
    }
}

/// Calls a provider member through the prelude's `__callProvider` and unwraps its envelope.
///
/// The member may be async - a provider's stream is produced as it is consumed, an OAuth flow awaits
/// its own login - so the answer is a promise, settled by draining the job queue (and, through
/// [`pump_once`], any queued timer or child process). The envelope is the prelude's, the same one
/// `__callTool` uses.
fn call_provider(
    ctx: &Ctx<'_>,
    provider: &str,
    member: &str,
    arguments: &str,
) -> Result<Json, String> {
    let call: Function<'_> = ctx
        .globals()
        .get("__callProvider")
        .map_err(|error| format!("the prelude's __callProvider is missing: {error}"))?;
    let result: Value<'_> = call
        .call((provider.to_owned(), member.to_owned(), arguments.to_owned()))
        .map_err(|error| describe(ctx, error))?;
    let text = match result.clone().into_promise() {
        Some(promise) => drive_promise(ctx, promise)?,
        None => result
            .into_string()
            .and_then(|string| string.to_string().ok())
            .ok_or_else(|| "__callProvider did not return a promise or a string".to_owned())?,
    };
    let entry: Json = serde_json::from_str(&text)
        .map_err(|error| format!("a provider member's answer was not JSON: {error}"))?;
    if entry.get("ok").and_then(Json::as_bool) == Some(true) {
        Ok(entry.get("value").cloned().unwrap_or(Json::Null))
    } else {
        // A provider member's failure is reported as its message, like every other handler's: the
        // stack names the line for the log, not for the error the host records.
        let message = entry
            .get("error")
            .and_then(Json::as_str)
            .unwrap_or("the provider member threw");
        log_stack(message, entry.get("stack").and_then(Json::as_str));
        Err(message.to_owned())
    }
}

/// Calls a provider member through the prelude's `__callProviderStream` and unwraps its envelope.
///
/// The member's events do not come back here: each one is written to `token`'s sink through
/// `__host.providerStreamEmit` as the extension's own stream yields it. This call returns when that
/// stream ends (or throws), so the caller's reader sees the events while the call is still running.
fn call_provider_stream(
    ctx: &Ctx<'_>,
    provider: &str,
    member: &str,
    arguments: &str,
    token: u64,
) -> Result<(), String> {
    let call: Function<'_> = ctx
        .globals()
        .get("__callProviderStream")
        .map_err(|error| format!("the prelude's __callProviderStream is missing: {error}"))?;
    let result: Value<'_> = call
        .call((
            provider.to_owned(),
            member.to_owned(),
            arguments.to_owned(),
            token as f64,
        ))
        .map_err(|error| describe(ctx, error))?;
    let text = match result.clone().into_promise() {
        Some(promise) => {
            // Mark the stream in flight: the pump now serves the host's queued event dispatches while
            // this promise is suspended, which is what keeps `message_start`/`message_update` from
            // waiting for the whole response.
            let previous = STREAM_DEPTH.with(|depth| {
                let previous = depth.get();
                depth.set(previous + 1);
                previous
            });
            let driven = drive_promise(ctx, promise);
            STREAM_DEPTH.with(|depth| depth.set(previous));
            driven?
        }
        None => result
            .into_string()
            .and_then(|string| string.to_string().ok())
            .ok_or_else(|| "a provider member's stream call answered no envelope".to_owned())?,
    };
    let entry: Json = serde_json::from_str(&text)
        .map_err(|error| format!("a provider member's stream answer was not JSON: {error}"))?;
    if entry.get("ok").and_then(Json::as_bool) == Some(true) {
        Ok(())
    } else {
        let message = entry
            .get("error")
            .and_then(Json::as_str)
            .unwrap_or("the provider member threw");
        log_stack(message, entry.get("stack").and_then(Json::as_str));
        Err(message.to_owned())
    }
}

/// Delivers one event, and answers the reply list and the handler tags it left behind.
fn serve_emit(ctx: &Ctx<'_>, json: &str) -> EmitAnswer {
    let json = emit(ctx, json);
    let handler_tags = handler_tags(ctx);
    EmitAnswer { json, handler_tags }
}

/// Serves requests that arrived while a provider stream has this thread suspended.
///
/// The agent loop dispatches `message_start`/`message_update` to extensions and awaits the answer
/// before it publishes the event. A provider member that streams holds this thread inside
/// `__callProviderStream` for the length of the response, so without this the first dispatch would
/// wait for the stream to end - which is exactly the "text appears all at once" behaviour the
/// incremental path exists to remove. Serving the queue here is what the original gets from running
/// the extension on its single event loop: the stream's promise is suspended while the event runs.
///
/// Only the observation-shaped requests are served (`Emit`, `EventBus`, `HandlerTags`). Anything
/// else - a tool call, another provider call, shutdown - is put back for the dispatch loop, so the
/// re-entrant path cannot reorder work the caller expects to complete in order.
fn service_reentrant(ctx: &Ctx<'_>) -> Result<bool, String> {
    if STREAM_DEPTH.with(Cell::get) == 0 {
        return Ok(false);
    }
    let Some(incoming) = REQUEST_SOURCE.with(|slot| slot.borrow().clone()) else {
        return Ok(false);
    };
    let mut served = false;
    loop {
        let request = match incoming.try_recv() {
            Ok(request) => request,
            Err(std::sync::mpsc::TryRecvError::Empty) => break,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
        };
        match request {
            Request::Emit { json, reply } => {
                let answer = serve_emit(ctx, &json);
                let _ = reply.send(answer);
                served = true;
            }
            Request::EmitOne { json, index, reply } => {
                // `on_event_at` asks index by index, and the runner awaits each answer before the
                // agent loop can publish the event. Serving it here is what lets a `message_update`
                // handler - or an extension with no handler at all - answer while the provider's
                // own stream is still running.
                let answer = emit_one(ctx, &json, index);
                let handler_tags = handler_tags(ctx);
                let tag = serde_json::from_str::<Json>(&json)
                    .ok()
                    .and_then(|event| event.get("type").and_then(Json::as_str).map(str::to_owned))
                    .unwrap_or_default();
                let (name, path) = EXTENSION_IDENTITY
                    .with(|slot| slot.borrow().clone())
                    .unwrap_or_default();
                let value = answer.map_err(|failure| {
                    ExtensionError::new(&name, tag, failure.message)
                        .with_path(path)
                        .with_stack(failure.stack)
                });
                let _ = reply.send(OneAnswer {
                    value,
                    handler_tags,
                });
                served = true;
            }
            Request::EventBus {
                channel,
                token,
                payload,
            } => {
                let deliver: Function<'_> = ctx
                    .globals()
                    .get("__eventBusDeliver")
                    .map_err(|error| format!("the prelude has no event bus: {error}"))?;
                deliver
                    .call::<_, ()>((channel, token, payload))
                    .map_err(|error| describe(ctx, error))?;
                served = true;
            }
            Request::HandlerTags { reply } => {
                let _ = reply.send(handler_tags(ctx));
                served = true;
            }
            other => REQUEST_BACKLOG.with(|backlog| backlog.borrow_mut().push_back(other)),
        }
    }
    Ok(served)
}

/// Delivers one event and drains the job queue so an async handler settles.
fn emit(ctx: &Ctx<'_>, json: &str) -> Result<String, String> {
    let emit: Function<'_> = ctx
        .globals()
        .get("__emit")
        .map_err(|error| format!("the prelude's __emit is missing: {error}"))?;
    let result: Value<'_> = emit
        .call((json.to_owned(),))
        .map_err(|error| describe(ctx, error))?;

    // `__emit` returns a promise, because it awaits each handler. The answer is obtained by draining
    // the job queue until the promise settles, which is what makes `async` handlers work.
    if let Some(promise) = result.clone().into_promise() {
        return drive_promise(ctx, promise);
    }
    result
        .into_string()
        .map(|string| string.to_string().unwrap_or_default())
        .ok_or_else(|| "__emit did not return a promise or a string".to_owned())
}

/// Runs one unit of the extension's deferred work: a queued child process or the next due timer.
///
/// Answers `false` when nothing is queued, which is how [`settle_promise`] learns the handler is
/// waiting on something this build cannot settle. The JavaScript side owns the queue and the
/// sleeping; this only calls it, so the two stay in one place.
fn pump_once(ctx: &Ctx<'_>) -> Result<bool, String> {
    let globals = ctx.globals();
    let pump: rquickjs::Function = globals
        .get("__pumpOnce")
        .map_err(|error| format!("the prelude installs no timer pump: {error}"))?;
    if pump
        .call::<_, bool>(())
        .map_err(|error| format!("the timer pump failed: {error}"))?
    {
        return Ok(true);
    }
    // Nothing ran, but a live child may simply be between writes: its event reaches this thread
    // through the pump, and a loaded machine can take longer than one pass to produce it. Waiting a
    // moment and looping is what keeps a handler that awaits a process from being reported as
    // awaiting something nothing settles.
    let live: Option<rquickjs::Function> = globals.get("__pumpHasLiveChildren").ok();
    let waiting = live
        .and_then(|f| f.call::<_, bool>(()).ok())
        .unwrap_or(false);
    if waiting {
        std::thread::sleep(std::time::Duration::from_millis(2));
        return Ok(true);
    }
    Ok(false)
}

/// Runs one idle pump round: queued children, watchers, host-fed streams and due timers.
///
/// The difference from [`pump_once`] is that this never sleeps waiting for a distant timer, so the
/// request loop can call it between requests without adding latency. The job queue is drained
/// after, because a watch listener or timer callback that awaits would otherwise stay suspended -
/// which is exactly the background-delivery bug this exists for.
fn idle_pump(ctx: &Ctx<'_>) -> Result<bool, String> {
    let globals = ctx.globals();
    let pump: Function<'_> = globals
        .get("__pumpIdle")
        .map_err(|error| format!("the prelude installs no idle pump: {error}"))?;
    let ran = match pump.call::<_, bool>(()) {
        Ok(ran) => ran,
        Err(error) => {
            // A listener that throws while idle must not leave the exception pending for the next
            // request, and must not stop the thread. `describe` reads it back (which clears it) and
            // the report goes to the extension log.
            let message = describe(ctx, error);
            if !message.is_empty() {
                eprintln!("{message}");
            }
            return Ok(false);
        }
    };
    if ran {
        let mut jobs = 0usize;
        while ctx.execute_pending_job() {
            jobs += 1;
            if jobs > 100_000 {
                return Err("the idle pump left the job queue spinning".to_owned());
            }
        }
    }
    Ok(ran)
}

/// Runs the job queue until `promise` settles.
///
/// The queue is drained with `execute_pending_job` in a loop. A promise that never settles would spin
/// forever, so the number of jobs is bounded: a handler that leaves a dangling `await` is reported
/// rather than hanging the extension's thread, and Pi's equivalent is a stalled-job error.
fn settle_promise<'js>(ctx: &Ctx<'js>, promise: &rquickjs::Promise<'js>) -> Result<(), String> {
    /// How many jobs one event may run. A handler that awaits something unsatisfiable would otherwise
    /// keep the queue non-empty forever.
    const MAX_JOBS: usize = 1_000_000;

    // Drain the queue. Each job may schedule more (an `await` resumes one job and may reach the next
    // `await`), so the loop runs until the queue is empty; the promise's state then says whether the
    // handler settled.
    // A wall-clock backstop: a handler that keeps scheduling zero-delay work would otherwise spin
    // the pump until `MAX_JOBS`, which is minutes of CPU. A real handler settles far sooner; the ones
    // that do not are spinning, and reporting that beats hanging the extension's thread.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let mut jobs = 0;
    loop {
        if std::time::Instant::now() > deadline {
            return Err(
                "a handler is still running after 120s; it schedules work that never settles"
                    .to_owned(),
            );
        }
        while ctx.execute_pending_job() {
            jobs += 1;
            // The deadline is checked inside the drain too: a job that schedules another job keeps
            // this inner loop running, and checking only at the top would never get the chance.
            if jobs % 1024 == 0 && std::time::Instant::now() > deadline {
                return Err(
                    "a handler is still running after 120s; its job queue never empties".to_owned(),
                );
            }
            if jobs > MAX_JOBS {
                return Err(
                    "a handler left the job queue spinning; it awaits something nothing settles"
                        .to_owned(),
                );
            }
        }
        // A provider stream holds this thread while its promise is pending. Serve the host's queued
        // events here, so an awaited `message_update` dispatch does not wait for the response to end.
        if service_reentrant(ctx)? {
            jobs += 1;
            if jobs > MAX_JOBS {
                return Err(
                    "a handler left the job queue spinning; it awaits something nothing settles"
                        .to_owned(),
                );
            }
            continue;
        }
        // A handler that awaits a `setTimeout` or a child process is waiting on the pump, not on the
        // job queue. `__pumpOnce` runs one queued child or the next due timer (sleeping on this thread
        // until it is due) and answers whether it ran anything, so the queue is drained again after it.
        if !pump_once(ctx)? {
            break;
        }
        jobs += 1;
        if jobs > MAX_JOBS {
            return Err(
                "a handler left timers or child processes firing; it waits on something that never ends"
                    .to_owned(),
            );
        }
    }
    match promise.state() {
        rquickjs::promise::PromiseState::Pending => {
            Err("a handler's promise never settled; it awaits something nothing settles".to_owned())
        }
        rquickjs::promise::PromiseState::Resolved => Ok(()),
        rquickjs::promise::PromiseState::Rejected => {
            // `result()` throws the rejection reason into the context instead of returning it, so the
            // reason is read back with `catch`. Without this the reason every failure carries - a
            // module resolution error, a throwing top-level `await` - is reported as `undefined`.
            let _ = promise.result::<Value<'js>>();
            let reason = ctx.catch();
            Err(describe_value(ctx, reason))
        }
    }
}

/// Runs the job queue until `promise` settles, then returns its string value.
fn drive_promise<'js>(ctx: &Ctx<'js>, promise: rquickjs::Promise<'js>) -> Result<String, String> {
    settle_promise(ctx, &promise)?;
    // `result::<String>()` is `Option<Result<String>>`: the outer `None` is a promise with no result,
    // the inner `Err` a conversion failure.
    promise
        .result::<String>()
        .ok_or_else(|| "the resolved promise has no value".to_owned())?
        .map_err(|error| format!("the reply list was not a string: {error}"))
}

/// Renders a QuickJS exception as the text a user should read.
fn describe(ctx: &Ctx<'_>, error: rquickjs::Error) -> String {
    match error {
        rquickjs::Error::Exception => {
            let exception = ctx.catch();
            describe_value(ctx, exception)
        }
        other => other.to_string(),
    }
}

/// Renders a value that was thrown, using its message and stack when it has them.
fn describe_value(ctx: &Ctx<'_>, value: Value<'_>) -> String {
    if let Some(object) = value.clone().into_object() {
        let message: Option<String> = object.get("message").ok();
        let stack: Option<String> = object.get("stack").ok();
        return match (message, stack) {
            (Some(message), Some(stack)) => format!("{message}\n{stack}"),
            (Some(message), None) => message,
            (None, _) => format!("{value:?}"),
        };
    }
    if let Some(string) = value.clone().into_string() {
        return string.to_string().unwrap_or_default();
    }
    let _ = ctx;
    format!("{value:?}")
}

/// Renders a factory failure with the extension's name attached.
fn describe_for(name: &str, ctx: &Ctx<'_>, error: rquickjs::Error) -> String {
    let detailed = describe(ctx, error);
    if detailed.contains(name) {
        detailed
    } else {
        format!("{name}: {detailed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    /// The probe extension: a message renderer built from `Text` + `Box` + `Spacer`, run through
    /// `__host.uiRender` at load, and two renderers that answer nothing and throw.
    ///
    /// `PI_UI_RENDER_PROBE` points at a copy on disk, which is how the probe kept in
    /// `~/.hermes/cache/scratch/ui-render-probe/probe.js` is driven; without it this source runs.
    const EMBEDDED_PROBE: &str = r#"// A probe for the extension-renderer bridge.
//
// It registers a message renderer built from `@earendil-works/pi-tui` components, then asks the host -
// through `__host.uiRender`, the in-VM side of the entry point the interactive mode reaches with
// `JsExtension::render_ui` - to run that renderer and answer its tree. A second renderer hands the
// answer back, so a host (or a test) can read exactly what `__host.uiRender` produced with no file and
// no environment variable: `render_ui("message", "probe-dump", …)` returns a `Text` whose content is
// the JSON answer.
import { Box, Container, Spacer, Text } from "@earendil-works/pi-tui";

export default function probe(pi) {
	// A container with a spacer, a backgrounded box holding two text rows, and an accent colour taken
	// from the live theme - the shape every installed renderer builds.
	pi.registerMessageRenderer("probe-card", (message, options, theme) => {
		if (message === null || typeof message !== "object") return undefined;
		const container = new Container();
		container.addChild(new Spacer(1));
		const box = new Box(1, 0, (text) => theme.bg("toolSuccessBg", text));
		box.addChild(new Text(theme.fg("accent", String(message.title ?? "probe")), 0, 0));
		box.addChild(new Text(`${theme.bold("row:")} ${String(message.row ?? 1)}`, 1, 0));
		container.addChild(box);
		return options.expanded ? container : new Text(String(message.title ?? "probe"), 0, 0);
	});

	// A hand-written component - the shape pi-subagents' supervisor card and control notice have. It
	// has no tree node, so the bridge renders it in the VM at the row's width and carries its lines.
	class Card {
		render(width) {
			const body = Math.max(1, width - 2);
			return [
				`╭${"─".repeat(body)}╮`,
				`│${"card".padEnd(body)}│`,
				`╰${"─".repeat(body)}╯`,
			];
		}
		invalidate() {}
	}
	pi.registerMessageRenderer("probe-card-lines", () => new Card());

	// "No opinion" and "threw" are both the default row.
	pi.registerMessageRenderer("probe-none", () => undefined);
	pi.registerMessageRenderer("probe-throw", () => {
		throw new Error("probe renderer threw on purpose");
	});

	// The in-VM host function, run for the row the host will ask for.
	const answer = __host.uiRender(
		"message",
		"probe-card",
		JSON.stringify({ title: "hello", row: 2 }),
		JSON.stringify({ expanded: true, outputPad: 1, width: 24 }),
	);

	// The answer, handed back as a plain text row.
	pi.registerMessageRenderer("probe-dump", () => new Text(answer, 0, 0));
}"#;

    /// `__host.uiRender` runs a renderer the extension registered and answers its tree.
    ///
    /// The renderer is a closure in the VM, so this is the only way the host can draw a custom row.
    /// The test loads a real extension; the extension calls the host function at load and hands the
    /// answer back through a second renderer, and `JsExtension::render_ui` asks for the same row over
    /// [`Request::UiRender`]. The two answers must be identical, because both run the same JavaScript.
    #[test]
    fn ui_render_answers_the_tree_a_renderer_built() {
        let source = match std::env::var("PI_UI_RENDER_PROBE") {
            Ok(path) => std::fs::read_to_string(&path).expect("the named probe is readable"),
            Err(_) => EMBEDDED_PROBE.to_owned(),
        };
        let host = HostBridge::new("/work", "tui");
        let extension = JsExtension::load("probe", "/probe/probe.js", &source, Arc::clone(&host))
            .expect("the probe extension loads");

        // What `__host.uiRender` answered inside the VM, carried back as a text row.
        let dumped = extension
            .render_ui("message", "probe-dump", &Json::Null, &json!({}))
            .expect("the extension's thread answers")
            .expect("the dump renderer produced a row");
        let text = dumped["text"].as_str().expect("a text node");
        let answer: Json = serde_json::from_str(text).expect("the answer is JSON");
        println!("{}", serde_json::to_string_pretty(&answer).expect("pretty"));

        let tree = answer.get("tree").expect("the renderer produced a tree");
        assert_eq!(tree["kind"], "container");
        let children = tree["children"].as_array().expect("a children array");
        assert_eq!(children.len(), 2);
        assert_eq!(children[0], json!({ "kind": "spacer", "lines": 1 }));

        let box_node = &children[1];
        assert_eq!(box_node["kind"], "box");
        assert_eq!(box_node["paddingX"], 1);
        assert_eq!(box_node["paddingY"], 0);
        // The box's background painter was recovered by painting a sentinel through it.
        assert!(
            box_node["bg"]["open"]
                .as_str()
                .is_some_and(|open| open.starts_with('\u{1b}')),
            "the background painter's open sequence survives: {box_node:?}"
        );
        let rows = box_node["children"].as_array().expect("box children");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["kind"], "text");
        assert_eq!(rows[0]["paddingX"], 0);
        assert!(
            rows[0]["text"]
                .as_str()
                .is_some_and(|text| text.starts_with('\u{1b}') && text.contains("hello")),
            "the accent-coloured title is the theme's own escape: {rows:?}"
        );
        assert_eq!(rows[1]["paddingX"], 1);
        assert_eq!(rows[1]["text"], "\u{1b}[1mrow:\u{1b}[22m 2");

        // The host-side entry point answers the same tree: one JavaScript entry point, two ways in.
        let via_host = extension
            .render_ui(
                "message",
                "probe-card",
                &json!({ "title": "hello", "row": 2 }),
                &json!({ "expanded": true, "outputPad": 1, "width": 24 }),
            )
            .expect("the extension's thread answers")
            .expect("the renderer produced a tree");
        assert_eq!(&via_host, tree);

        // `undefined` and a throw are both "no opinion": the caller draws its default row.
        assert!(
            extension
                .render_ui("message", "probe-none", &Json::Null, &json!({}))
                .expect("answered")
                .is_none()
        );
        assert!(
            extension
                .render_ui("message", "probe-throw", &Json::Null, &json!({}))
                .expect("answered")
                .is_none()
        );
        // A thrown renderer is recorded, so a broken renderer is visible rather than silently generic.
        assert!(
            extension
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.reason.contains("threw on purpose")),
            "{:?}",
            extension.diagnostics()
        );
        // A hand-written component (no tree node of its own) is rendered in the VM at the row's
        // width and carried as literal lines - the path pi-subagents' supervisor card takes.
        let card = extension
            .render_ui(
                "message",
                "probe-card-lines",
                &Json::Null,
                &json!({ "width": 8 }),
            )
            .expect("answered")
            .expect("the card rendered");
        assert_eq!(card["kind"], "lines");
        assert_eq!(card["width"], 8);
        assert_eq!(card["lines"], json!(["╭──────╮", "│card  │", "╰──────╯"]));

        // No renderer, or the wrong table, is `None` rather than an error.
        assert!(
            extension
                .render_ui("entry", "probe-card", &Json::Null, &json!({}))
                .expect("answered")
                .is_none()
        );
        assert_eq!(
            extension.renderer_types("message"),
            vec![
                "probe-card".to_owned(),
                "probe-card-lines".to_owned(),
                "probe-none".to_owned(),
                "probe-throw".to_owned(),
                "probe-dump".to_owned()
            ]
        );
    }

    /// A model transport that yields its deltas with a pause between them.
    ///
    /// `stream` is refused on purpose: the incremental entry point (`stream_with`) is the route under
    /// test, and a buffered answer must not be what the extension ends up replaying.
    struct PacedModels;

    impl crate::core::extensions::model_access::ModelAccess for PacedModels {
        fn has_configured_auth(&self, _: &Json) -> bool {
            true
        }

        fn complete(&self, _: &Json, _: &Json, _: Option<Json>) -> Result<Json, String> {
            Err("the paced transport is streaming only".to_owned())
        }

        fn stream(&self, _: bool, _: &Json, _: &Json, _: Option<Json>) -> Result<Json, String> {
            Err("the paced transport is streaming only".to_owned())
        }

        fn stream_with(
            &self,
            _: bool,
            _: &Json,
            _: &Json,
            _: Option<Json>,
            sink: &mut dyn FnMut(Json),
        ) -> Result<Json, String> {
            for (index, delta) in ["one", "two", "three", "four"].into_iter().enumerate() {
                if index > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(120));
                }
                sink(json!({ "type": "text_delta", "contentIndex": 0, "delta": delta }));
            }
            sink(json!({ "type": "done", "reason": "stop" }));
            Ok(Json::Null)
        }

        fn find(&self, _: &str, _: &str) -> Option<Json> {
            None
        }

        fn models(&self, _: Option<&str>) -> Vec<Json> {
            Vec::new()
        }

        fn unregister_provider(&self, _: &str) {}

        fn unregister_virtual_model(&self, _: &str, _: &str) {}
    }

    /// An extension-provided provider streams before the host request finishes.
    ///
    /// This is the fidelity gap the incremental path exists to close. The extension's own
    /// `streamSimple` transforms every delta (it appends `!`), and the test reads the host stream as
    /// it fills: the first delta must arrive well before the adapter has produced its last one, and
    /// every delta must be marked, which is only possible if the extension's per-chunk code ran on
    /// each chunk rather than on a finished list.
    #[test]
    fn a_provider_extension_streams_deltas_before_the_request_finishes() {
        use crate::core::extensions::model_access::ModelAccess;
        use pi_ai_core::stream::AssistantMessageEvent;
        use std::time::{Duration, Instant};

        let provider = format!("paced-{}", std::process::id());
        let source = format!(
            r#"
            const piAi = require("@earendil-works/pi-ai");
            module.exports = function (api) {{
                api.registerProvider("{provider}", {{
                    name: "Paced",
                    api: "openai-completions",
                    baseUrl: "https://paced.test/v1",
                    models: [{{ id: "paced-1", contextWindow: 1000, maxTokens: 100 }}],
                    streamSimple: function (model, context, options) {{
                        const output = piAi.createAssistantMessageEventStream();
                        (async function () {{
                            try {{
                                for await (const event of piAi.streamSimple(model, context, options)) {{
                                    if (event.type === "text_delta") {{
                                        output.push({{ ...event, delta: event.delta + "!" }});
                                    }} else {{
                                        output.push(event);
                                    }}
                                    if (event.type === "done" || event.type === "error") break;
                                }}
                            }} finally {{
                                output.end();
                            }}
                        }})();
                        return output;
                    }},
                }});
            }};
            "#
        );
        let host = HostBridge::new("/work", "print");
        host.bind_models(Arc::new(PacedModels) as Arc<dyn ModelAccess>);
        let extension = JsExtension::load("paced", "/paced/paced.js", &source, Arc::clone(&host))
            .expect("the provider extension loads");

        let streams =
            crate::extensions::js::provider_bridge::streams_for(&provider, "openai-completions")
                .expect("the registration's stream members are bridged");
        let model: pi_ai_core::Model = serde_json::from_value(json!({
            "id": "paced-1",
            "name": "Paced",
            "api": "openai-completions",
            "provider": provider,
            "baseUrl": "https://paced.test/v1",
            "reasoning": false,
            "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 1000,
            "maxTokens": 100
        }))
        .expect("the probe model");

        let started = Instant::now();
        let stream = (streams.stream_simple)(
            &model,
            &pi_ai_core::TranscriptContext::normalize(pi_ai_core::context::Context::default()),
            pi_ai::apply_auth::ComposedRequest {
                model: pi_ai_core::AnyModel::Chat(model.clone()),
                api_key: None,
                headers: None,
                env: None,
                identity: None,
                provider_options: None,
            },
        );

        let mut deltas: Vec<(Duration, String)> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            // Drain what is queued before asking whether the stream finished: the terminal event
            // and the last delta can be translated from one poll, and stopping on `is_finished`
            // would drop the delta queued in front of it.
            if let Some(event) = stream.next() {
                if let AssistantMessageEvent::TextDelta { delta, .. } = event {
                    deltas.push((started.elapsed(), delta));
                }
                continue;
            }
            if stream.is_finished() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the extension's stream never finished; deltas so far: {deltas:?}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        let texts: Vec<&str> = deltas.iter().map(|(_, delta)| delta.as_str()).collect();
        assert_eq!(
            texts,
            vec!["one!", "two!", "three!", "four!"],
            "every delta crossed the extension's own stream, and its transformation ran on each one"
        );
        let first = deltas.first().expect("a first delta").0;
        let last = deltas.last().expect("a last delta").0;
        assert!(
            first < Duration::from_millis(250),
            "the first delta must arrive before the adapter finishes (~360ms); it took {first:?}"
        );
        assert!(
            last - first >= Duration::from_millis(250),
            "the deltas must be spread over the adapter's production, not delivered in one burst: \
             first {first:?}, last {last:?}"
        );
        drop(extension);
    }
}
