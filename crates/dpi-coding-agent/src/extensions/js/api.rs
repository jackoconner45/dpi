// The one Rust object a JavaScript extension can reach directly: `__host`.
//
// Everything else crosses as JSON. This object exists because a handful of members cannot be a value:
// registering a tool hands over a function the host must call later, and `exec` is a request the host
// performs. Both are rare enough that crossing on demand is cheaper than marshalling them per event.
//
// ## What is here and what is not
//
// Only members whose implementation exists in this build. A member that needs a live UI or a model
// runtime bound into the bridge is absent from the bridge, and the prelude turns its absence into a
// named diagnostic rather than a silent no-op - so an extension learns which build lacks what, instead
// of believing a registration worked.
//
// Every method does the cheapest possible thing: read a field the host already holds, or record a
// request. None of them block on the host, because the extension's thread is the one calling and a
// blocked extension thread cannot answer the event that is in flight.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use dpi_ai_core::JsonValue;
use rquickjs::{Ctx, Function, Object, Result as JsResult, Value};
use serde_json::{Map, Value as Json, json};

use crate::core::extensions::model_access::ModelAccess;
use crate::core::extensions::session_access::SessionAccess;
use crate::mcp_servers::{
    McpServerRegistry, McpServerRequest, register_extension_server, registered_mcp_servers_json,
};

/// What the host exposes to an extension's `__host`.
///
/// A plain data struct rather than a trait: the values are read at arbitrary points during an event,
/// and the extension's thread must not wait for the host thread to answer. The host updates this, the
/// extension reads it, and nothing blocks.
#[derive(Debug)]
pub struct HostBridge {
    /// The directory the current dispatch is for, refreshed per event.
    cwd: std::sync::Mutex<String>,
    /// The mode the current dispatch is in, refreshed per event.
    mode: std::sync::Mutex<String>,
    idle: AtomicBool,
    project_trusted: AtomicBool,
    thinking_level: String,
    aborted: AtomicBool,
    /// Registrations the extension reported, as `(kind, name)` in report order.
    registrations: std::sync::Mutex<Vec<(String, String)>>,
    /// Diagnostics the prelude raised, such as a deferred member being called.
    diagnostics: std::sync::Mutex<Vec<ApiDiagnostic>>,
    /// `exec` requests the extension made, which the host performs after the event returns.
    ///
    /// Queued rather than performed: an extension's thread answering an event must not itself run a
    /// subprocess, because dpi's `ctx.exec` is host work and its result is awaited by the handler. The
    /// queue keeps the "must not block" rule and lets the host decide when to run it.
    exec_requests: std::sync::Mutex<Vec<String>>,
    /// How many times a member was called that this build cannot honour.
    deferred_calls: AtomicI64,
    /// Commands extensions registered, in report order.
    commands: std::sync::Mutex<Vec<CommandSpec>>,
    /// Tools extensions registered, in report order.
    tools: std::sync::Mutex<Vec<ToolSpec>>,
    /// Flags extensions registered, with the defaults they declared.
    flags: std::sync::Mutex<Vec<FlagSpec>>,
    /// Flag values the host replayed or changed, as JSON text.
    flag_values: std::sync::Mutex<Vec<(String, String)>>,
    /// Provider definitions extensions registered before `bindCore` can install them.
    providers: std::sync::Mutex<Vec<ProviderRegistration>>,
    /// The callable provider members each extension installed, as `(owner, provider, member)`.
    ///
    /// A registration's functions are JavaScript, so the host cannot hold them as data: it holds a
    /// *handle* per function, which posts a call to the owning extension's thread and waits for the
    /// JSON answer. The lookup table those handles live in is
    /// [`crate::extensions::js::provider_bridge`]'s registry, keyed by `(provider, member)` - the
    /// composer has only a provider id to ask with, never a bridge instance, and a provider-only VM
    /// registers into the same table. What is kept here is the *lifecycle*: which extension owns
    /// which handle, so stopping or reloading it drops exactly those and leaves another extension's
    /// alone.
    provider_members: std::sync::Mutex<Vec<(String, String, String)>>,
    /// Virtual model definitions queued for the same reason.
    virtual_models: std::sync::Mutex<Vec<String>>,
    /// The MCP servers extensions registered, and the registry they land in.
    ///
    /// dpi's `runtime.mcpServers` is one registry per runtime, and the MCP extension connects whatever
    /// it lists at `session_start` and on every `mcp_servers_change`. The bridge is handed the same
    /// `Arc` so `dpi.getMcpServers()` answers the live registry rather than an empty list, and so a
    /// registration made here is one the built-in extension can see and connect.
    mcp_servers: std::sync::Mutex<Bound<McpServerRegistry>>,
    /// Servers registered or unregistered through the bridge, waiting for their owner to apply them.
    ///
    /// A queue rather than an immediate write for the reason the provider queue exists: the call comes
    /// from the extension's own thread inside a factory, where a refusal has to become a load
    /// diagnostic rather than a thrown exception, and `take_*` semantics are what make applying it
    /// once - at load, or before a read - the same thing.
    mcp_requests: std::sync::Mutex<Vec<McpServerRequest>>,
    /// The boundary state for the handler currently running, as JSON text.
    ///
    /// The engine owns event serialisation, so the preview a boundary handler reads crosses here
    /// instead of being added to the event by the runner.
    boundary: std::sync::Mutex<String>,
    /// The session the dispatch belongs to, which `ctx.sessionManager` reads.
    ///
    /// Refreshed from the dispatching [`crate::extensions::ExtensionHost`], which is the only object
    /// that knows: a bridge outlives one session when extensions are reloaded.
    session: std::sync::Mutex<SessionView>,
    /// The notifications handlers raised through `ctx.ui.notify`.
    ///
    /// dpi hands a headless run a no-op UI context, so there is nothing to draw; recording them is what
    /// lets a host with a UI drain them, and a test observe what a handler told the user.
    notifications: std::sync::Mutex<Vec<Notification>>,
    /// Where a notification is delivered the moment it is raised.
    ///
    /// A UI host installs one so `ctx.ui.notify` draws while the handler is still running, which is
    /// what the original does: its `notify` calls straight into the mode's line writer. A host with no
    /// UI leaves this empty and the record above is the whole effect.
    notification_sink: std::sync::Mutex<Bound<dyn Fn(&str, &str) + Send + Sync>>,
    /// The session an extension reads and writes through `ctx.sessionManager` and the action members.
    ///
    /// Bound once, after the session exists - the binding is built before it - so this is an
    /// `Option`: a bridge with nothing bound answers an empty transcript and refuses a write, which
    /// is what a runner driven by a test and a host that never bound a session both get.
    session_access: std::sync::Mutex<Bound<dyn SessionAccess>>,
    /// The model runtime an extension reaches through `ctx.modelRegistry`.
    ///
    /// Bound by the same host call as the session, and for the same reason: the binding exists
    /// before either does.
    models: std::sync::Mutex<Bound<dyn ModelAccess>>,
    /// `ctx.ui` state: what the extension set, keyed by `"<kind>/<name>"`.
    ///
    /// The interactive renderer draws the status lines and widgets from here; a headless run records
    /// them so a test can read what an extension asked for instead of losing it.
    ui_state: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
    /// Where a `ctx.ui` dialog goes.
    ///
    /// A host with an interface installs one and answers with the user's choice; with none installed
    /// the answer is "cancelled", which is dpi's no-op UI context and the only honest headless answer.
    dialog_sink: std::sync::Mutex<Bound<dyn Fn(&str, &str) -> String + Send + Sync>>,
    /// Live child processes an extension started with `spawn`.
    ///
    /// `spawn` returns immediately and its stdio arrives as events, which is what makes a long-lived
    /// child (an MCP server, a watcher) possible: the reader threads push into [`Self::child_events`]
    /// and the extension's pump drains them between QuickJS jobs.
    children: std::sync::Mutex<std::collections::BTreeMap<u64, ChildHandle>>,
    /// Child events waiting for the extension's pump, in arrival order.
    child_events: std::sync::Mutex<Vec<ChildEvent>>,
    /// The next child id.
    next_child_id: AtomicI64,
    /// Live path watchers an extension started with `fs.watch`, by id.
    ///
    /// The same shape as [`Self::children`], for the same reason: `fs.watch` returns at once and the
    /// poll thread pushes the events it sees into [`Self::watch_events`], which the extension's pump
    /// drains between QuickJS jobs. A watcher is kept here so `close()` can stop its thread and so an
    /// extension that stops takes its watchers with it.
    watches: std::sync::Mutex<std::collections::BTreeMap<u64, WatchHandle>>,
    /// Watch events waiting for the extension's pump, in arrival order.
    watch_events: std::sync::Mutex<Vec<WatchEvent>>,
    /// The next watch id.
    next_watch_id: AtomicI64,
    /// Event sinks for provider members that stream (a `streamSimple`/`stream` call in flight).
    ///
    /// A streaming provider member runs on this extension's thread, so the events it produces cannot
    /// be handed back as the one JSON answer a handle returns. They cross through a per-call
    /// channel instead: `__host.providerStreamEmit(token, eventJson)` is called by the prelude as
    /// the extension yields each event, and [`Self::open_provider_stream`]'s reader translates them
    /// into the host's own `AssistantMessageEventStream` while the call is still running.
    provider_streams:
        std::sync::Mutex<std::collections::BTreeMap<u64, std::sync::mpsc::Sender<String>>>,
    /// The next provider stream token.
    next_provider_stream: AtomicI64,
    /// `api.events`: the bus extensions publish on and subscribe to.
    ///
    /// Each extension runs in its own VM on its own thread, so the bus cannot be an object in one of
    /// them. The host owns the channel table and hands a message to every subscriber's thread, which
    /// is what makes `pi.events.emit` reach another extension exactly as the original's shared
    /// `EventEmitter` does.
    event_bus: std::sync::Mutex<EventBus>,
}

/// A child process an extension started, as the handle its stream events come from.
struct ChildHandle {
    /// The process, so `kill` can signal it.
    child: std::process::Child,
    /// Its stdin, so `child.stdin.write` reaches the process.
    stdin: Option<std::process::ChildStdin>,
}

impl std::fmt::Debug for ChildHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChildHandle")
            .field("pid", &self.child.id())
            .finish()
    }
}

/// One event a child produced, waiting for the extension's pump.
#[derive(Clone, Debug)]
struct ChildEvent {
    id: u64,
    kind: String,
    data: String,
}

/// A path watcher an extension started with `fs.watch`.
///
/// The mechanism is the poll [`crate::utils::fs_watch::path_revision`] documents for `watchFile`:
/// this build has no `inotify` binding and the workspace no `notify` dependency, so a thread compares
/// the revision of the watched path (and, for a directory, each entry under it) and reports what
/// moved. The trait is implemented rather than skipped so the type stays the one
/// [`crate::utils::fs_watch`] describes - a `close` that is safe to call twice and an `is_active` a
/// retry could decide on.
struct WatchHandle {
    /// The extension that started the watch, so stopping it can close this one.
    owner: String,
    /// The watched path, as the extension named it.
    path: String,
    /// The poll thread and the flag that stops it.
    watcher: PollWatcher,
}

impl std::fmt::Debug for WatchHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WatchHandle")
            .field("owner", &self.owner)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// A watcher over [`crate::utils::fs_watch::path_revision`], the host side of the poll.
struct PollWatcher {
    /// Cleared by `close`; the thread checks it between slices of its interval.
    active: Arc<AtomicBool>,
    /// The thread, joined by `close` so a closed watcher cannot deliver one more event.
    thread: Option<std::thread::JoinHandle<()>>,
}

impl crate::utils::fs_watch::Watcher for PollWatcher {
    fn close(&mut self) -> Result<(), crate::utils::fs_watch::WatchError> {
        self.active.store(false, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        Ok(())
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }
}

impl std::fmt::Debug for PollWatcher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PollWatcher")
            .field(
                "active",
                &<Self as crate::utils::fs_watch::Watcher>::is_active(self),
            )
            .finish_non_exhaustive()
    }
}

/// One event a watch produced, waiting for the extension's pump.
#[derive(Clone, Debug)]
struct WatchEvent {
    /// The watch that produced it.
    id: u64,
    /// The extension that started the watch.
    ///
    /// One bridge is shared by every extension of a runner, so the queue holds every extension's
    /// events. The pump drains only its own: an extension that took a sibling's event would deliver
    /// it to a watcher id it does not know and drop it.
    owner: String,
    /// `change`, `rename`, `error` or `close`.
    kind: String,
    /// The name Node passes as the listener's second argument, when it has one.
    filename: Option<String>,
    /// The message an `error` carries.
    message: String,
    /// The `code` an `error` carries, empty for every other kind.
    code: String,
}

/// How long a watch's poll waits between comparisons.
///
/// `node:fs.watch` is an inotify watch in Node and this build has no inotify binding, so the
/// mechanism is the poll [`crate::utils::fs_watch::path_revision`] already documents: compare the
/// `mtime`/`ctime`/size triple. A tenth of a second is below the delay extensions put on top of an
/// event anyway (`pi-subagents` coalesces result files at 50ms) and cheap for the handful of paths a
/// session watches.
const WATCH_POLL_INTERVAL_MS: u64 = 100;

/// The paths one watch tracks, keyed by the name the event reports, and their revisions.
type WatchSnapshot = std::collections::BTreeMap<String, crate::utils::fs_watch::PathRevision>;

/// The `code` a Node file-system error carries, which an extension branches on.
fn fs_error_code(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::NotFound => "ENOENT",
        std::io::ErrorKind::PermissionDenied => "EACCES",
        std::io::ErrorKind::NotADirectory => "ENOTDIR",
        std::io::ErrorKind::IsADirectory => "EISDIR",
        _ => "EIO",
    }
}

/// One `fs.watch` event, in the shape the pump hands to the extension.
fn watch_event(owner: &str, id: u64, kind: &str, filename: Option<String>) -> WatchEvent {
    WatchEvent {
        id,
        owner: owner.to_owned(),
        kind: kind.to_owned(),
        filename,
        message: String::new(),
        code: String::new(),
    }
}

/// The name a watch reports for its own path: the last component, as Node's `filename` is.
fn watch_display_name(path: &str) -> String {
    std::path::Path::new(path).file_name().map_or_else(
        || path.to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Every path under `dir`, one level deep (or every level when `recursive`).
///
/// A symlink is reported but not followed: a recursive scan that followed one could walk a cycle, and
/// Node's recursive watch does not cross a symlink either.
fn scan_directory(
    dir: &std::path::Path,
    prefix: &str,
    recursive: bool,
    snapshot: &mut WatchSnapshot,
) -> Result<(), std::io::Error> {
    for entry in std::fs::read_dir(dir)? {
        // An entry that cannot be read raced with its own removal; the next poll reports the rename
        // rather than this one failing the whole scan.
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        let file_type = entry.file_type().ok();
        let is_directory = file_type.is_some_and(|kind| kind.is_dir());
        // A directory is tracked by presence only: its own `mtime` moves whenever a file inside it is
        // written, and reporting that as a `change` of the directory would be an event Node's inotify
        // watch does not produce. A directory that appears or disappears is still a `rename`.
        let revision = if is_directory {
            directory_revision()
        } else {
            match crate::utils::fs_watch::path_revision(&path.to_string_lossy()) {
                Some(revision) => revision,
                None => continue,
            }
        };
        if is_directory && recursive {
            let _ = scan_directory(&path, &relative, recursive, snapshot);
        }
        snapshot.insert(relative, revision);
    }
    Ok(())
}

/// The constant revision a directory is tracked with.
fn directory_revision() -> crate::utils::fs_watch::PathRevision {
    crate::utils::fs_watch::PathRevision {
        modified_ns: 0,
        changed_ns: 0,
        size: 0,
    }
}

/// The revision of everything one watch tracks, or the error that stopped the scan.
fn watch_scan(root: &str, recursive: bool) -> Result<WatchSnapshot, std::io::Error> {
    let metadata = std::fs::metadata(root)?;
    let mut snapshot = WatchSnapshot::new();
    if !metadata.is_dir() {
        if let Some(revision) = crate::utils::fs_watch::path_revision(root) {
            snapshot.insert(watch_display_name(root), revision);
        }
        return Ok(snapshot);
    }
    scan_directory(std::path::Path::new(root), "", recursive, &mut snapshot)?;
    Ok(snapshot)
}

/// Whether the directory that holds `path` is gone, which makes the watch unrecoverable.
fn watch_parent_missing(path: &str) -> bool {
    match std::path::Path::new(path).parent() {
        Some(parent) => !parent.as_os_str().is_empty() && std::fs::metadata(parent).is_err(),
        None => false,
    }
}

/// The poll loop behind one `fs.watch`.
///
/// Node reports a path that is deleted or replaced as `rename` and keeps the watcher, so a path that
/// comes back is one more `rename`; this does the same, which is what `pi-subagents` relies on when a
/// result file is written to a temporary name and moved into place. A watch that cannot recover - the
/// directory holding it is gone, or the poll fails for another reason - reports `error` once and
/// stops, rather than polling a path that can never return.
fn poll_watch(
    bridge: &Arc<HostBridge>,
    owner: &str,
    id: u64,
    root: &str,
    recursive: bool,
    active: &AtomicBool,
) {
    let mut previous = watch_scan(root, recursive).ok();
    let mut seen = previous.is_some();
    while active.load(Ordering::SeqCst) {
        // Sliced so `close` joins in at most ten milliseconds rather than most of an interval.
        let mut slept = 0;
        while slept < WATCH_POLL_INTERVAL_MS {
            if !active.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            slept += 10;
        }
        match watch_scan(root, recursive) {
            Ok(current) => {
                if seen {
                    if let Some(previous) = &previous {
                        for (name, revision) in &current {
                            match previous.get(name) {
                                None => bridge.push_watch_event(watch_event(
                                    owner,
                                    id,
                                    "rename",
                                    Some(name.clone()),
                                )),
                                Some(before) if before.differs_from(revision) => bridge
                                    .push_watch_event(watch_event(
                                        owner,
                                        id,
                                        "change",
                                        Some(name.clone()),
                                    )),
                                Some(_) => {}
                            }
                        }
                        for name in previous.keys() {
                            if !current.contains_key(name) {
                                bridge.push_watch_event(watch_event(
                                    owner,
                                    id,
                                    "rename",
                                    Some(name.clone()),
                                ));
                            }
                        }
                    }
                } else {
                    // A path that reappeared is a rename, as it is in Node.
                    bridge.push_watch_event(watch_event(
                        owner,
                        id,
                        "rename",
                        Some(watch_display_name(root)),
                    ));
                    seen = true;
                }
                previous = Some(current);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if seen {
                    bridge.push_watch_event(watch_event(
                        owner,
                        id,
                        "rename",
                        Some(watch_display_name(root)),
                    ));
                    seen = false;
                    previous = None;
                }
                if watch_parent_missing(root) {
                    bridge.push_watch_event(WatchEvent {
                        id,
                        owner: owner.to_owned(),
                        kind: "error".to_owned(),
                        filename: Some(watch_display_name(root)),
                        message: format!("ENOENT: no such file or directory, watch '{root}'"),
                        code: "ENOENT".to_owned(),
                    });
                    break;
                }
            }
            Err(error) => {
                bridge.push_watch_event(WatchEvent {
                    id,
                    owner: owner.to_owned(),
                    kind: "error".to_owned(),
                    filename: Some(watch_display_name(root)),
                    message: format!("{}: {}, watch '{root}'", fs_error_code(&error), error),
                    code: fs_error_code(&error).to_owned(),
                });
                break;
            }
        }
    }
    // The watcher stopped on its own (an error, or a path that cannot come back), so the pump has to
    // say so: an `FSWatcher` Node stopped emitting for is closed.
    bridge.push_watch_event(watch_event(owner, id, "close", None));
}

/// The event bus's state: who subscribed to which channel, and how to reach each extension.
#[derive(Default)]
struct EventBus {
    /// Channel name to the `(owner, token)` pairs listening on it.
    subscriptions: std::collections::BTreeMap<String, Vec<(String, u64)>>,
    /// Owner (an extension's path) to the function that delivers into its thread.
    delivery: std::collections::BTreeMap<String, Box<dyn Fn(&str, u64, &str) + Send + Sync>>,
}

impl std::fmt::Debug for EventBus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The delivery closures have no representation worth printing; the channel table is the part a
        // diagnostic reads.
        formatter
            .debug_struct("EventBus")
            .field("subscriptions", &self.subscriptions)
            .field("owners", &self.delivery.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// A capability slot that can still derive `Debug`.
///
/// `dyn SessionAccess` and `dyn ModelAccess` are not `Debug` - they are capabilities, not values to
/// print - and the bridge is logged through by name only, so the wrapper prints whether one is bound.
struct Bound<T: ?Sized>(Option<Arc<T>>);

impl<T: ?Sized> Default for Bound<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T: ?Sized> std::fmt::Debug for Bound<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("Bound")
            .field(&self.0.is_some())
            .finish()
    }
}

/// The session members `ctx.sessionManager` answers, which is the part of dpi's
/// `ReadonlySessionManager` an extension here reads.
///
/// `getEntries` answers an empty list: this bridge has no transcript store, and inventing entries
/// would be worse than an extension seeing a session with nothing in it yet.
#[derive(Clone, Debug, Default)]
struct SessionView {
    id: Option<String>,
    file: Option<String>,
    model: Option<Json>,
}

/// One `ctx.ui.notify` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    /// The message, as the handler wrote it.
    pub message: String,
    /// `info`, `warning` or `error`; empty when the handler passed none.
    pub level: String,
}

/// A command an extension registered.
///
/// The owner is the extension's path, which is what dpi's `RegisteredCommand.sourceInfo` names: the
/// bridge is shared by every extension of one runner, so the registrations carry the extension that
/// made them rather than the bridge's own identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    /// The path of the extension that registered it.
    pub owner: String,
    /// The name without the leading slash.
    pub name: String,
    /// The one-line description.
    pub description: String,
}

/// A tool an extension registered, as the host needs it.
///
/// Everything a host exposes to a model except the `execute` function, which stays on the extension's
/// thread and is reached through [`crate::extensions::js::engine::JsExtension::call_tool`]: a function
/// cannot cross the boundary as a value, so the definition is described here and called there.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    /// The path of the extension that registered it.
    pub owner: String,
    /// The name the model calls.
    pub name: String,
    /// The one-line label a renderer shows.
    pub label: String,
    /// What the tool does, which is the model-facing description.
    pub description: String,
    /// The parameters schema, as the extension built it.
    pub parameters: Option<Json>,
    /// The one-line hint a prompt lists the tool under.
    pub prompt_snippet: String,
    /// The rules a prompt lists for using the tool.
    pub prompt_guidelines: Vec<String>,
    /// What the tool does to the world, when it declared it.
    pub annotations: Option<Json>,
}

/// What a flag's value is, as `registerFlag`'s `type` declares it.
///
/// dpi requires the member and validates the default against it; the bridge records it because
/// `--flag` handling is decided by it: a boolean flag ignores the command line's value and stores
/// `true`, and a string flag without a value is an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagKind {
    /// `--name`, set to `true`.
    Boolean,
    /// `--name=value`, which requires the value.
    String,
}

impl FlagKind {
    /// The kind a `type` member names, or the kind its default implies when the member is absent.
    ///
    /// dpi requires `type` and rejects a default that disagrees with it, so an extension that states it
    /// is taken at its word. One that omits it - a scripted extension is not type-checked - is read
    /// from the default instead: a string default is a `string` flag, which is what makes
    /// `--name=value` reach it rather than being ignored as a boolean.
    #[must_use]
    fn parse(value: Option<&Json>, default: Option<&Json>) -> Self {
        match value.and_then(Json::as_str) {
            Some("string") => FlagKind::String,
            Some("boolean") => FlagKind::Boolean,
            Some(_) => FlagKind::Boolean,
            None => match default {
                Some(Json::String(_)) => FlagKind::String,
                _ => FlagKind::Boolean,
            },
        }
    }
}

/// A flag an extension registered.
///
/// The description is the flag's own, which is what `--help` prints; both fallbacks around it (the
/// extension's path when it declared none) are the host's, as in the original.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlagSpec {
    /// The path of the extension that registered it.
    pub owner: String,
    /// The flag's name.
    pub name: String,
    /// What the flag does, as the extension declared it.
    pub description: Option<String>,
    /// Whether it takes a value.
    pub kind: FlagKind,
    /// Its declared default, as JSON text, when it had one.
    pub default: Option<String>,
}

/// A provider an extension registered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderRegistration {
    /// The provider's name.
    pub name: String,
    /// Its configuration, as JSON text.
    pub config: String,
}

impl HostBridge {
    /// A bridge for a headless run: print mode, not trusting the project, nothing pending.
    #[must_use]
    pub fn new(cwd: impl Into<String>, mode: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            cwd: std::sync::Mutex::new(cwd.into()),
            mode: std::sync::Mutex::new(mode.into()),
            idle: AtomicBool::new(true),
            project_trusted: AtomicBool::new(false),
            thinking_level: "medium".to_owned(),
            aborted: AtomicBool::new(false),
            registrations: std::sync::Mutex::new(Vec::new()),
            diagnostics: std::sync::Mutex::new(Vec::new()),
            exec_requests: std::sync::Mutex::new(Vec::new()),
            deferred_calls: AtomicI64::new(0),
            commands: std::sync::Mutex::new(Vec::new()),
            tools: std::sync::Mutex::new(Vec::new()),
            flags: std::sync::Mutex::new(Vec::new()),
            flag_values: std::sync::Mutex::new(Vec::new()),
            providers: std::sync::Mutex::new(Vec::new()),
            provider_members: std::sync::Mutex::new(Vec::new()),
            virtual_models: std::sync::Mutex::new(Vec::new()),
            mcp_servers: std::sync::Mutex::new(Bound::default()),
            mcp_requests: std::sync::Mutex::new(Vec::new()),
            boundary: std::sync::Mutex::new(String::new()),
            session: std::sync::Mutex::new(SessionView::default()),
            notifications: std::sync::Mutex::new(Vec::new()),
            session_access: std::sync::Mutex::new(Bound::default()),
            models: std::sync::Mutex::new(Bound::default()),
            event_bus: std::sync::Mutex::new(EventBus::default()),
            ui_state: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            children: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            child_events: std::sync::Mutex::new(Vec::new()),
            next_child_id: AtomicI64::new(1),
            watches: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            watch_events: std::sync::Mutex::new(Vec::new()),
            next_watch_id: AtomicI64::new(1),
            provider_streams: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            next_provider_stream: AtomicI64::new(1),
            dialog_sink: std::sync::Mutex::new(Bound::default()),
            notification_sink: std::sync::Mutex::new(Bound::default()),
        })
    }

    /// Binds the session an extension reads and writes through `ctx.sessionManager`.
    ///
    /// Called once by a host after the session exists. A second call replaces the handle, which is
    /// what a session reload wants; a bridge never bound answers an empty transcript.
    pub fn bind_session(&self, access: Arc<dyn SessionAccess>) {
        if let Ok(mut slot) = self.session_access.lock() {
            slot.0 = Some(access);
        }
    }

    /// The bound session, or `None`.
    pub(crate) fn session_access(&self) -> Option<Arc<dyn SessionAccess>> {
        self.session_access
            .lock()
            .ok()
            .and_then(|slot| slot.0.clone())
    }

    /// Binds the model runtime an extension reaches through `ctx.modelRegistry`.
    ///
    /// Bound by the same host call as the session: a binding with no runtime answers
    /// `hasConfiguredAuth` false and refuses `complete` by name, which is what a runner driven by a
    /// test gets.
    pub fn bind_models(&self, access: Arc<dyn ModelAccess>) {
        if let Ok(mut slot) = self.models.lock() {
            slot.0 = Some(access);
        }
    }

    /// The bound model runtime, or `None`.
    pub(crate) fn models(&self) -> Option<Arc<dyn ModelAccess>> {
        self.models.lock().ok().and_then(|slot| slot.0.clone())
    }

    /// Opens an event sink for one streaming provider member call.
    ///
    /// `events` is the sending half the caller already holds; the prelude's
    /// `__host.providerStreamEmit` writes into it, and [`Self::close_provider_stream`] drops it so
    /// the caller's reader loop ends after the extension's thread has answered.
    pub(crate) fn open_provider_stream(&self, events: std::sync::mpsc::Sender<String>) -> u64 {
        let token = self.next_provider_stream.fetch_add(1, Ordering::SeqCst) as u64;
        self.provider_streams
            .lock()
            .expect("the provider stream mutex is never poisoned")
            .insert(token, events);
        token
    }

    /// Records one event a streaming provider member produced.
    ///
    /// Called from the extension's thread inside `__callProviderStream`; a token that has been
    /// closed (the reader went away, or the call finished) drops the event, which is what an aborted
    /// stream wants.
    pub(crate) fn emit_provider_stream(&self, token: u64, event: &str) {
        if let Some(sender) = self
            .provider_streams
            .lock()
            .expect("the provider stream mutex is never poisoned")
            .get(&token)
        {
            let _ = sender.send(event.to_owned());
        }
    }

    /// Closes an event sink, which ends the reader's loop.
    pub(crate) fn close_provider_stream(&self, token: u64) {
        self.provider_streams
            .lock()
            .expect("the provider stream mutex is never poisoned")
            .remove(&token);
    }

    /// Refreshes the values a dispatch reports, which the extension's context reads per event.
    ///
    /// The dispatcher's [`crate::extensions::ExtensionHost`] is the authority, not the bridge: the
    /// bridge is constructed at load and the host it answers for changes per dispatch.
    pub fn refresh(&self, host: &dyn crate::extensions::ExtensionHost) {
        if let Ok(mut cwd) = self.cwd.lock() {
            *cwd = host.cwd().to_owned();
        }
        if let Ok(mut mode) = self.mode.lock() {
            *mode = host.mode().as_str().to_owned();
        }
        self.set_idle(host.is_idle());
        self.set_project_trusted(host.is_project_trusted());
        if let Ok(mut session) = self.session.lock() {
            session.id = host.session_id().map(str::to_owned);
            session.file = host.session_file().map(str::to_owned);
            session.model = host.model().map(|(provider, model)| {
                Json::Object(Map::from_iter([
                    ("provider".to_owned(), Json::String(provider.to_owned())),
                    ("id".to_owned(), Json::String(model.to_owned())),
                ]))
            });
        }
    }

    /// The session's id, which `ctx.sessionManager.getSessionId()` answers.
    fn session_id(&self) -> String {
        self.session
            .lock()
            .ok()
            .and_then(|session| session.id.clone())
            .unwrap_or_default()
    }

    /// The session's file, which `ctx.sessionManager.getSessionFile()` answers.
    fn session_file(&self) -> String {
        self.session
            .lock()
            .ok()
            .and_then(|session| session.file.clone())
            .unwrap_or_default()
    }

    /// The model the dispatch would use, as the object `ctx.model` reads, or `null`.
    ///
    /// The dispatch records the pair the session selected; `ctx.model` is a whole model in the
    /// original, so the catalog fills in the rest - `api`, `baseUrl`, the limits - which is what lets
    /// an extension compare its own registration's `api` against the session's selection (and is
    /// what `dpi-commandcode-provider` does at session start). A pair the catalog does not know
    /// answers the pair alone rather than nothing.
    fn current_model(&self) -> String {
        let Some(selected) = self
            .session
            .lock()
            .ok()
            .and_then(|session| session.model.clone())
        else {
            return Json::Null.to_string();
        };
        let found = selected
            .get("provider")
            .and_then(Json::as_str)
            .zip(selected.get("id").and_then(Json::as_str))
            .and_then(|(provider, id)| self.models()?.find(provider, id));
        match found {
            Some(model) => model.to_string(),
            None => selected.to_string(),
        }
    }

    /// Records one `ctx.ui.notify` call and reports whether a UI drew it.
    ///
    /// The `bool` is what a Rust-side caller needs: a host without a UI (a print run, a test) has no
    /// sink, so the caller still has to put the line somewhere - the original writes it to stderr
    /// there. `notify` drops the answer because a scripted extension has nowhere to use it.
    pub fn notify_with_sink(&self, message: String, level: String) -> bool {
        self.notifications
            .lock()
            .expect("the notification mutex is never poisoned")
            .push(Notification {
                message: message.clone(),
                level: level.clone(),
            });
        // A host with a UI installed a sink, so the line is drawn as the handler raises it - the
        // original's `notify` writes into the mode's own line writer at the same point.
        let sink = self
            .notification_sink
            .lock()
            .expect("the sink mutex is never poisoned")
            .0
            .clone();
        match sink {
            Some(sink) => {
                sink(&message, &level);
                true
            }
            None => false,
        }
    }

    /// Records one `ctx.ui.notify` call.
    pub fn notify(&self, message: String, level: String) {
        let _ = self.notify_with_sink(message, level);
    }

    /// Installs the sink a UI host draws `ctx.ui.notify` with.
    ///
    /// Called once when a host binds its UI; a host without one leaves it empty and the recorded list
    /// above is the whole effect, which is the original's headless behaviour.
    pub fn set_notification_sink(&self, sink: Arc<dyn Fn(&str, &str) + Send + Sync>) {
        if let Ok(mut slot) = self.notification_sink.lock() {
            slot.0 = Some(sink);
        }
    }

    /// The notifications handlers raised, in call order.
    #[must_use]
    pub fn notifications(&self) -> Vec<Notification> {
        self.notifications
            .lock()
            .expect("the notification mutex is never poisoned")
            .clone()
    }

    /// Sets whether the agent is idle, which extensions poll through `ctx.isIdle()`.
    pub fn set_idle(&self, idle: bool) {
        self.idle.store(idle, Ordering::SeqCst);
    }

    /// Sets whether the project is trusted, which `ctx.isProjectTrusted()` reads.
    pub fn set_project_trusted(&self, trusted: bool) {
        self.project_trusted.store(trusted, Ordering::SeqCst);
    }

    /// The `(kind, name)` pairs the extension registered, in report order.
    #[must_use]
    pub fn registrations(&self) -> Vec<(String, String)> {
        self.registrations
            .lock()
            .expect("the registration mutex is never poisoned")
            .clone()
    }

    /// The diagnostics raised so far.
    #[must_use]
    pub fn diagnostics(&self) -> Vec<ApiDiagnostic> {
        self.diagnostics
            .lock()
            .expect("the diagnostics mutex is never poisoned")
            .clone()
    }

    /// Takes the `exec` requests queued since the last call.
    #[must_use]
    pub fn take_exec_requests(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .exec_requests
                .lock()
                .expect("the exec mutex is never poisoned"),
        )
    }

    /// How many unavailable members were called, which a load report surfaces.
    #[must_use]
    pub fn deferred_calls(&self) -> i64 {
        self.deferred_calls.load(Ordering::SeqCst)
    }

    /// The commands extensions registered, in report order.
    #[must_use]
    pub fn commands(&self) -> Vec<CommandSpec> {
        self.commands
            .lock()
            .expect("the command mutex is never poisoned")
            .clone()
    }

    /// Records a command registration, attributed to `owner`.
    pub fn register_command(&self, owner: String, name: String, description: String) {
        self.commands
            .lock()
            .expect("the command mutex is never poisoned")
            .push(CommandSpec {
                owner,
                name,
                description,
            });
    }

    /// The tools extensions registered, in report order.
    #[must_use]
    pub fn tools(&self) -> Vec<ToolSpec> {
        self.tools
            .lock()
            .expect("the tool mutex is never poisoned")
            .clone()
    }

    /// Records a tool registration from the description the prelude reported, attributed to `owner`.
    pub fn register_tool(&self, owner: String, description: &str) {
        let Ok(description) = serde_json::from_str::<Json>(description) else {
            return;
        };
        let name = description
            .get("name")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned();
        let spec = ToolSpec {
            owner,
            name,
            label: text(&description, "label"),
            description: text(&description, "description"),
            parameters: description.get("parameters").cloned(),
            prompt_snippet: text(&description, "promptSnippet"),
            prompt_guidelines: description
                .get("promptGuidelines")
                .and_then(Json::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(Json::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            annotations: description.get("annotations").cloned(),
        };
        self.tools
            .lock()
            .expect("the tool mutex is never poisoned")
            .push(spec);
    }

    /// The flags extensions registered, with their defaults.
    #[must_use]
    pub fn flags(&self) -> Vec<FlagSpec> {
        self.flags
            .lock()
            .expect("the flag mutex is never poisoned")
            .clone()
    }

    /// Records a flag registration, its kind, its description and its default, in report order.
    pub fn register_flag(
        &self,
        owner: String,
        name: String,
        description: Option<String>,
        kind: FlagKind,
        default: Option<String>,
    ) {
        self.flags
            .lock()
            .expect("the flag mutex is never poisoned")
            .push(FlagSpec {
                owner,
                name,
                description,
                kind,
                default,
            });
    }

    /// Overrides a flag's value, which a reload replays.
    pub fn set_flag(&self, name: String, value: String) {
        let mut values = self
            .flag_values
            .lock()
            .expect("the flag value mutex is never poisoned");
        match values.iter_mut().find(|(existing, _)| *existing == name) {
            Some((_, slot)) => *slot = value,
            None => values.push((name, value)),
        }
    }

    /// A flag's current value, from an override or its declared default, as JSON text.
    #[must_use]
    pub fn flag_value(&self, name: &str) -> String {
        if let Some((_, value)) = self
            .flag_values
            .lock()
            .expect("the flag value mutex is never poisoned")
            .iter()
            .find(|(existing, _)| existing == name)
        {
            return value.clone();
        }
        self.flags()
            .into_iter()
            .find(|flag| flag.name == name)
            .and_then(|flag| flag.default)
            .unwrap_or_default()
    }

    /// The flag values set on this bridge, for a reload to replay.
    #[must_use]
    pub fn flag_values(&self) -> Vec<(String, String)> {
        self.flag_values
            .lock()
            .expect("the flag value mutex is never poisoned")
            .clone()
    }

    /// The values `getFlagValues` reports: every registered flag's effective value, in registration
    /// order.
    ///
    /// Effective means the override when the command line set one and the declared default otherwise,
    /// which is the original's `runtime.flagValues`: registration inserts the first declared default,
    /// and `applyExtensionFlagValues` replaces the entry in place. A name two extensions registered
    /// keeps the first value, and a flag that declared no default and was never set is absent, as
    /// `Map` iteration finds nothing for it.
    #[must_use]
    pub fn effective_flag_values(&self) -> Vec<(String, JsonValue)> {
        let mut values: Vec<(String, JsonValue)> = Vec::new();
        for flag in self.flags() {
            if values.iter().any(|(name, _)| *name == flag.name) {
                continue;
            }
            let text = self.flag_value(&flag.name);
            if text.is_empty() {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Json>(&text) {
                values.push((flag.name, JsonValue::from(value)));
            }
        }
        values
    }

    /// Takes the provider registrations queued during loading.
    #[must_use]
    pub fn take_provider_registrations(&self) -> Vec<ProviderRegistration> {
        std::mem::take(
            &mut *self
                .providers
                .lock()
                .expect("the provider mutex is never poisoned"),
        )
    }

    /// The provider registrations queued so far, without consuming them.
    ///
    /// `bindCore` takes the queue once and installs it; an extension's own thread reads it *before*
    /// that, when it builds a handle for every function member its registration declares. Taking
    /// would lose the registration the host still has to install, so this is a clone.
    #[must_use]
    pub fn provider_registrations(&self) -> Vec<ProviderRegistration> {
        self.providers
            .lock()
            .expect("the provider mutex is never poisoned")
            .clone()
    }

    /// Binds the registry `dpi.getMcpServers()` answers and `dpi.registerMcpServer()` writes into.
    ///
    /// Called by the host that owns the registry - the extension binding, or the loader's runtime -
    /// before any extension loads, because a registration made inside a factory must land in the table
    /// the MCP extension reads at `session_start`.
    pub fn bind_mcp_servers(&self, registry: Arc<McpServerRegistry>) {
        if let Ok(mut slot) = self.mcp_servers.lock() {
            slot.0 = Some(registry);
        }
    }

    /// The registry bound to this bridge, or `None`.
    #[must_use]
    pub fn mcp_servers(&self) -> Option<Arc<McpServerRegistry>> {
        self.mcp_servers.lock().ok().and_then(|slot| slot.0.clone())
    }

    /// The MCP registrations queued through the bridge, consumed.
    #[must_use]
    pub fn take_mcp_server_requests(&self) -> Vec<McpServerRequest> {
        std::mem::take(
            &mut *self
                .mcp_requests
                .lock()
                .expect("the MCP request mutex is never poisoned"),
        )
    }

    /// Queues one registration or removal, `api.registerMcpServer` / `api.unregisterMcpServer`.
    ///
    /// The owner travels with the request because one bridge serves every scripted extension: the
    /// `__host` object is built per VM, but the queue behind it is the runtime's.
    pub fn queue_mcp_server_request(&self, request: McpServerRequest) {
        self.mcp_requests
            .lock()
            .expect("the MCP request mutex is never poisoned")
            .push(request);
    }

    /// Applies the queued registrations to the bound registry.
    ///
    /// Returns the refusals as `(owner, message)`, in call order - the owner is the extension path the
    /// failure belongs to, which is what a load report files it under. A bridge with no registry
    /// keeps its queue: the host that owns one is the only thing that can apply it, and dropping the
    /// requests here would lose a registration the loader still has to report on.
    pub fn apply_mcp_server_requests(&self) -> Vec<(String, String)> {
        let Some(registry) = self.mcp_servers() else {
            return Vec::new();
        };
        let mut failures = Vec::new();
        for request in self.take_mcp_server_requests() {
            match request {
                McpServerRequest::Register {
                    name,
                    config,
                    owner,
                } => {
                    let parsed = match JsonValue::parse(&config) {
                        Ok(parsed) => parsed,
                        Err(error) => {
                            failures.push((
                                owner.clone(),
                                format!(
                                    "Invalid MCP server registered by extension \"{owner}\": \
                                     the config is not JSON: {error}"
                                ),
                            ));
                            continue;
                        }
                    };
                    if let Err(message) =
                        register_extension_server(&registry, &name, &parsed, &owner)
                    {
                        failures.push((owner, message));
                    }
                }
                McpServerRequest::Unregister { name, owner } => {
                    registry.unregister(&name, &owner);
                }
            }
        }
        failures
    }

    /// The answer to `dpi.getMcpServers()`, as JSON text.
    ///
    /// Text rather than a QuickJS value for the reason every read crosses as text: a closure that
    /// returns a VM value leaves a reference alive when the runtime is freed and trips QuickJS's
    /// teardown assertion. The pending queue is applied first, so an extension that registers a
    /// server and reads the list in the same factory call sees its own registration, as the
    /// original's `Map` does.
    #[must_use]
    pub fn mcp_servers_json(&self) -> String {
        for (owner, message) in self.apply_mcp_server_requests() {
            self.diagnostics
                .lock()
                .expect("the diagnostics mutex is never poisoned")
                .push(ApiDiagnostic {
                    extension: owner,
                    member: "registerMcpServer".to_owned(),
                    reason: message,
                });
        }
        match self.mcp_servers() {
            Some(registry) => registered_mcp_servers_json(&registry.list()),
            None => "[]".to_owned(),
        }
    }

    /// Registers one callable provider member for `provider`, owned by the extension at `owner`.
    ///
    /// The handle posts the call to that extension's thread; see [`Self::provider_members`] for why
    /// the table itself lives in [`crate::extensions::js::provider_bridge`].
    pub fn register_provider_member(
        &self,
        owner: &str,
        provider: &str,
        member: &str,
        handle: crate::extensions::js::provider_bridge::ProviderMember,
    ) {
        crate::extensions::js::provider_bridge::register_member(owner, provider, member, handle);
        self.provider_members
            .lock()
            .expect("the provider member mutex is never poisoned")
            .push((owner.to_owned(), provider.to_owned(), member.to_owned()));
    }

    /// Registers the incremental route for one stream member.
    ///
    /// Kept in the same registry as the handle, so [`Self::clear_provider_members`] drops both with
    /// one call: a reloaded extension must not leave a streamer posting into a dead thread.
    pub fn register_provider_streamer(
        &self,
        owner: &str,
        provider: &str,
        member: &str,
        streamer: crate::extensions::js::provider_bridge::ProviderStreamer,
    ) {
        crate::extensions::js::provider_bridge::register_streamer(
            owner, provider, member, streamer,
        );
    }

    /// The `(provider, member)` handles `owner` installed, sorted.
    #[must_use]
    pub fn provider_members(&self, owner: &str) -> Vec<(String, String)> {
        let mut members: Vec<(String, String)> = self
            .provider_members
            .lock()
            .expect("the provider member mutex is never poisoned")
            .iter()
            .filter(|(existing, _, _)| existing == owner)
            .map(|(_, provider, member)| (provider.clone(), member.clone()))
            .collect();
        members.sort();
        members
    }

    /// Drops every provider member handle `owner` installed.
    ///
    /// Called when an extension's thread stops, which is what a reload does before it registers
    /// again: a stale handle would answer "no longer running" on every request of a provider the
    /// replacement might not have declared.
    pub fn clear_provider_members(&self, owner: &str) {
        crate::extensions::js::provider_bridge::remove_extension(owner);
        self.provider_members
            .lock()
            .expect("the provider member mutex is never poisoned")
            .retain(|(existing, _, _)| existing != owner);
    }

    /// Whether the dispatching mode can draw, which is dpi's `hasUI`.
    ///
    /// The same answer `__host.hasUI` gives the prelude, kept here so the theme members can ask
    /// without crossing the boundary twice. `rpc` counts because it renders a session a client shows.
    pub fn has_ui(&self) -> bool {
        self.mode
            .lock()
            .map(|mode| matches!(mode.as_str(), "tui" | "rpc"))
            .unwrap_or(false)
    }

    /// Records one `ctx.ui` setter.
    ///
    /// An empty value clears the row. For a setter whose row carries its body in the *name* - a
    /// widget is `widget:<key>/<lines>` - clearing the bare `widget:<key>` also drops the body rows,
    /// which is what `setWidget(key, undefined)` means: the original deletes the key from its map and
    /// the widget is gone. Without that, the previous body's row outlives the clear and the widget can
    /// never be removed.
    pub fn ui_set(&self, kind: &str, name: &str, value: &str) {
        let key = if name.is_empty() {
            kind.to_owned()
        } else {
            format!("{kind}/{name}")
        };
        let mut state = self
            .ui_state
            .lock()
            .expect("the ui state mutex is never poisoned");
        if value.is_empty() {
            state.remove(&key);
            if name.is_empty() {
                let prefix = format!("{key}/");
                state.retain(|existing, _| !existing.starts_with(&prefix));
            }
        } else {
            state.insert(key, value.to_owned());
        }
    }

    /// Reads one `ctx.ui` value back, for the getters that have one.
    #[must_use]
    pub fn ui_get(&self, kind: &str, name: &str) -> String {
        let key = if name.is_empty() {
            kind.to_owned()
        } else {
            format!("{kind}/{name}")
        };
        self.ui_state
            .lock()
            .expect("the ui state mutex is never poisoned")
            .get(&key)
            .cloned()
            .unwrap_or_default()
    }

    /// Everything an extension set, in key order, which is what a renderer draws.
    #[must_use]
    pub fn ui_state(&self) -> std::collections::BTreeMap<String, String> {
        self.ui_state
            .lock()
            .expect("the ui state mutex is never poisoned")
            .clone()
    }

    /// The working directory's git branch, `readonlyFooterData.getGitBranch()`.
    ///
    /// `None` when the directory is not a repository, when `git` is absent, or when the checkout is
    /// detached - which is what `git rev-parse --abbrev-ref HEAD` prints as `HEAD`. The original
    /// reads the same thing through its own `git` call, so a footer shows the same branch or no
    /// branch at all.
    fn git_branch(&self) -> Option<String> {
        let cwd = self.cwd.lock().ok()?.clone();
        let output = std::process::Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let branch = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if branch.is_empty() || branch == "HEAD" {
            None
        } else {
            Some(branch)
        }
    }

    /// Installs the answerer for `ctx.ui` dialogs. See [`Self::dialog_sink`].
    pub fn bind_dialog_sink(&self, sink: Box<dyn Fn(&str, &str) -> String + Send + Sync>) {
        *self
            .dialog_sink
            .lock()
            .expect("the dialog sink mutex is never poisoned") = Bound(Some(Arc::from(sink)));
    }

    /// Answers one dialog: the bound sink, or the cancel answer.
    #[must_use]
    pub fn ui_dialog(&self, kind: &str, request: &str) -> String {
        let sink = self
            .dialog_sink
            .lock()
            .expect("the dialog sink mutex is never poisoned");
        match sink.0.as_ref() {
            Some(sink) => sink(kind, request),
            None => "{\"cancelled\":true}".to_owned(),
        }
    }

    /// Starts a child process and answers its id.
    ///
    /// The child runs on its own; its stdout and stderr are read by two threads that push events for
    /// the extension's pump. `spawn` therefore returns at once, which is what a long-lived child (an
    /// MCP server, a watcher) requires: dpi's `spawn` does not wait either.
    pub fn spawn_child(
        self: &Arc<Self>,
        command: &str,
        args: &[String],
        cwd: Option<&str>,
    ) -> Result<u64, String> {
        use std::process::{Command, Stdio};
        let mut builder = Command::new(command);
        builder
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = cwd {
            builder.current_dir(cwd);
        }
        let mut child = builder.spawn().map_err(|error| error.to_string())?;
        let id = self.next_child_id.fetch_add(1, Ordering::SeqCst) as u64;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdin = child.stdin.take();
        let readers: Vec<(Box<dyn std::io::Read + Send>, &str)> = vec![
            match stdout {
                Some(stream) => (Box::new(stream), "stdout"),
                None => (Box::new(std::io::empty()), "stdout"),
            },
            match stderr {
                Some(stream) => (Box::new(stream), "stderr"),
                None => (Box::new(std::io::empty()), "stderr"),
            },
        ];
        for (stream, kind) in readers {
            let bridge = Arc::clone(self);
            let kind = kind.to_owned();
            std::thread::spawn(move || {
                use std::io::Read as _;
                let mut reader = std::io::BufReader::new(stream);
                let mut buffer = [0u8; 8192];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            let data = String::from_utf8_lossy(&buffer[..read]).into_owned();
                            bridge
                                .child_events
                                .lock()
                                .expect("the child event mutex is never poisoned")
                                .push(ChildEvent {
                                    id,
                                    kind: kind.clone(),
                                    data,
                                });
                        }
                    }
                }
            });
        }
        self.children
            .lock()
            .expect("the child mutex is never poisoned")
            .insert(id, ChildHandle { child, stdin });
        Ok(id)
    }

    /// Drains the pending child events, as the JSON the prelude's pump reads.
    #[must_use]
    pub fn take_child_events(&self) -> String {
        // A child that has exited gets its `exit`/`close` events queued here, once, so the pump's
        // single drain sees the whole story in arrival order.
        let exited: Vec<u64> = {
            let mut children = self
                .children
                .lock()
                .expect("the child mutex is never poisoned");
            let mut done = Vec::new();
            for (id, handle) in children.iter_mut() {
                if let Ok(Some(status)) = handle.child.try_wait() {
                    done.push((*id, status))
                }
            }
            for (id, status) in done {
                children.remove(&id);
                let mut events = self
                    .child_events
                    .lock()
                    .expect("the child event mutex is never poisoned");
                let code = status.code();
                events.push(ChildEvent {
                    id,
                    kind: "exit".to_owned(),
                    data: code.map_or_else(|| "null".to_owned(), |code| code.to_string()),
                });
                events.push(ChildEvent {
                    id,
                    kind: "close".to_owned(),
                    data: code.map_or_else(|| "null".to_owned(), |code| code.to_string()),
                });
            }
            Vec::new()
        };
        let _ = exited;
        let events = std::mem::take(
            &mut *self
                .child_events
                .lock()
                .expect("the child event mutex is never poisoned"),
        );
        let json: Vec<Json> = events
            .into_iter()
            .map(|event| {
                serde_json::json!({ "id": event.id, "kind": event.kind, "data": event.data })
            })
            .collect();
        Json::Array(json).to_string()
    }

    /// Whether any child is still running, which the pump uses to keep draining.
    #[must_use]
    pub fn has_children(&self) -> bool {
        !self
            .children
            .lock()
            .expect("the child mutex is never poisoned")
            .is_empty()
    }

    /// Starts watching `path` and answers the watch id.
    ///
    /// A path that is not there is a failure, which is what `fs.watch` throws `ENOENT` for before it
    /// returns a watcher. Once started the watch runs on its own thread: this method does not wait
    /// for anything, which is what a watch that lives for a session requires.
    ///
    /// # Errors
    ///
    /// The path cannot be read, with the `code` and `message` Node's `fs.watch` throws.
    pub fn start_watch(
        self: &Arc<Self>,
        owner: &str,
        path: &str,
        recursive: bool,
    ) -> Result<u64, (String, String)> {
        // `fs.watch` is synchronous in the one way that matters: a path it cannot watch throws now,
        // not through the `error` event. Node's message is `ENOENT: no such file or directory,
        // watch '<path>'`, and an extension compares the code.
        if let Err(error) = std::fs::metadata(path) {
            return Err((
                fs_error_code(&error).to_owned(),
                format!("{}: {}, watch '{path}'", fs_error_code(&error), error),
            ));
        }
        let id = self.next_watch_id.fetch_add(1, Ordering::SeqCst) as u64;
        let active = Arc::new(AtomicBool::new(true));
        let bridge = Arc::clone(self);
        let path_owned = path.to_owned();
        let owner_owned = owner.to_owned();
        let flag = Arc::clone(&active);
        let thread = std::thread::spawn(move || {
            poll_watch(&bridge, &owner_owned, id, &path_owned, recursive, &flag);
        });
        self.watches
            .lock()
            .expect("the watch mutex is never poisoned")
            .insert(
                id,
                WatchHandle {
                    owner: owner.to_owned(),
                    path: path.to_owned(),
                    watcher: PollWatcher {
                        active,
                        thread: Some(thread),
                    },
                },
            );
        Ok(id)
    }

    /// Stops one watch, answering whether it was running.
    pub fn close_watch(&self, id: u64) -> bool {
        let handle = self
            .watches
            .lock()
            .expect("the watch mutex is never poisoned")
            .remove(&id);
        match handle {
            Some(handle) => {
                // Boxed as the trait object `fs_watch` closes, so the "a close error is swallowed"
                // rule is the module's rather than a second copy here.
                let mut watcher: Box<dyn crate::utils::fs_watch::Watcher> =
                    Box::new(handle.watcher);
                crate::utils::fs_watch::close_watcher(Some(&mut watcher));
                self.forget_watch_events(&[id]);
                true
            }
            None => false,
        }
    }

    /// Closes every watch `owner` started.
    ///
    /// Called when an extension's thread stops: its watchers would otherwise keep polling paths on
    /// behalf of a VM that can no longer deliver the events, and a reload would leave one more poll
    /// thread per reload behind.
    pub fn clear_watches(&self, owner: &str) {
        let mut watches = self
            .watches
            .lock()
            .expect("the watch mutex is never poisoned");
        let closing: Vec<u64> = watches
            .iter()
            .filter(|(_, handle)| handle.owner == owner)
            .map(|(id, _)| *id)
            .collect();
        let mut closed = Vec::with_capacity(closing.len());
        for id in closing {
            if let Some(mut handle) = watches.remove(&id) {
                let _ = crate::utils::fs_watch::Watcher::close(&mut handle.watcher);
                closed.push(id);
            }
        }
        drop(watches);
        self.forget_watch_events(&closed);
    }

    /// Drops the queued events of watches that are closed.
    ///
    /// Nothing would drain them: an extension's pump only asks while it has a live watcher, so an
    /// event left behind would sit in the queue for the life of the bridge.
    fn forget_watch_events(&self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        self.watch_events
            .lock()
            .expect("the watch event mutex is never poisoned")
            .retain(|event| !ids.contains(&event.id));
    }

    /// The revision `fs.watchFile` polls, as JSON: `null` for a path that is not there.
    #[must_use]
    pub fn watch_revision(&self, path: &str) -> String {
        match crate::utils::fs_watch::path_revision(path) {
            Some(revision) => json!({
                "ok": true,
                "value": {
                    "mtimeMs": revision.modified_ns as f64 / 1_000_000.0,
                    "ctimeMs": revision.changed_ns as f64 / 1_000_000.0,
                    "size": revision.size,
                },
            })
            .to_string(),
            None => json!({ "ok": true, "value": Json::Null }).to_string(),
        }
    }

    /// Drains the pending watch events belonging to `owner`, as the JSON the prelude's pump reads.
    ///
    /// One bridge serves every extension of a runner, so another extension's events stay queued for
    /// its own pump rather than being handed to a VM with no watcher for that id.
    #[must_use]
    pub fn take_watch_events(&self, owner: &str) -> String {
        let mut queue = self
            .watch_events
            .lock()
            .expect("the watch event mutex is never poisoned");
        let mut mine = Vec::new();
        queue.retain(|event| {
            if event.owner == owner {
                mine.push(event.clone());
                false
            } else {
                true
            }
        });
        drop(queue);
        let json: Vec<Json> = mine
            .into_iter()
            .map(|event| {
                json!({
                    "id": event.id,
                    "kind": event.kind,
                    "filename": event.filename,
                    "message": event.message,
                    "code": event.code,
                })
            })
            .collect();
        Json::Array(json).to_string()
    }

    /// Queues one watch event for the extension's pump.
    fn push_watch_event(&self, event: WatchEvent) {
        self.watch_events
            .lock()
            .expect("the watch event mutex is never poisoned")
            .push(event);
    }

    /// How many watches are running, over every extension of this bridge.
    ///
    /// `spawn`'s [`Self::has_children`] counterpart, and the same use: a test or a diagnostic asks
    /// whether a watcher a handler started is really there.
    #[must_use]
    pub fn watch_count(&self) -> usize {
        self.watches
            .lock()
            .expect("the watch mutex is never poisoned")
            .len()
    }

    /// Writes to a child's stdin.
    pub fn child_write(&self, id: u64, text: &str) {
        use std::io::Write as _;
        let mut children = self
            .children
            .lock()
            .expect("the child mutex is never poisoned");
        if let Some(handle) = children.get_mut(&id)
            && let Some(stdin) = handle.stdin.as_mut()
        {
            let _ = stdin.write_all(text.as_bytes());
            let _ = stdin.flush();
        }
    }

    /// Closes a child's stdin, which is how a caller signals end of input.
    pub fn child_end(&self, id: u64) {
        let mut children = self
            .children
            .lock()
            .expect("the child mutex is never poisoned");
        if let Some(handle) = children.get_mut(&id) {
            handle.stdin = None;
        }
    }

    /// Signals a child, answering whether one was there to signal.
    pub fn child_kill(&self, id: u64) -> bool {
        let mut children = self
            .children
            .lock()
            .expect("the child mutex is never poisoned");
        match children.get_mut(&id) {
            Some(handle) => {
                let _ = handle.child.kill();
                true
            }
            None => false,
        }
    }

    /// Installs the function that hands one event-bus message to `owner`'s thread.
    ///
    /// Called once per extension, by the engine, with a closure that enqueues the message into that
    /// extension's own dispatch loop. Registering here rather than at first `on` is what lets an emit
    /// reach an extension that has not subscribed yet.
    pub fn register_event_bus(
        self: &Arc<Self>,
        owner: &str,
        deliver: Box<dyn Fn(&str, u64, &str) + Send + Sync>,
    ) {
        self.event_bus
            .lock()
            .expect("the event bus mutex is never poisoned")
            .delivery
            .insert(owner.to_owned(), deliver);
    }

    /// `api.events.on`: records one subscriber.
    pub fn events_subscribe(&self, owner: &str, channel: &str, token: u64) {
        let mut bus = self
            .event_bus
            .lock()
            .expect("the event bus mutex is never poisoned");
        let list = bus.subscriptions.entry(channel.to_owned()).or_default();
        if !list
            .iter()
            .any(|(entry, id)| entry == owner && *id == token)
        {
            list.push((owner.to_owned(), token));
        }
    }

    /// `api.events.off`: drops one subscriber.
    pub fn events_unsubscribe(&self, owner: &str, channel: &str, token: u64) {
        let mut bus = self
            .event_bus
            .lock()
            .expect("the event bus mutex is never poisoned");
        if let Some(list) = bus.subscriptions.get_mut(channel) {
            list.retain(|(entry, id)| !(entry == owner && *id == token));
        }
    }

    /// `api.events.emit`: hands `payload` to every subscriber of `channel`, including the emitter.
    ///
    /// Delivery is a queue push into each subscriber's dispatch loop, so an emit from inside a handler
    /// cannot re-enter the bus and cannot block on another extension's VM.
    pub fn events_emit(&self, channel: &str, payload: &str) {
        let bus = self
            .event_bus
            .lock()
            .expect("the event bus mutex is never poisoned");
        let Some(subscribers) = bus.subscriptions.get(channel).cloned() else {
            return;
        };
        for (owner, token) in subscribers {
            if let Some(deliver) = bus.delivery.get(&owner) {
                deliver(channel, token, payload);
            }
        }
    }

    /// Takes the virtual model definitions queued during loading.
    #[must_use]
    pub fn take_virtual_model_registrations(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .virtual_models
                .lock()
                .expect("the virtual model mutex is never poisoned"),
        )
    }

    /// The virtual model definitions queued so far, without consuming them.
    ///
    /// The counterpart of [`Self::provider_registrations`], for the same reason: the extension's own
    /// thread reads the queue to build a handle for each route *before* `bindCore` takes it.
    #[must_use]
    pub fn virtual_model_registrations(&self) -> Vec<String> {
        self.virtual_models
            .lock()
            .expect("the virtual model mutex is never poisoned")
            .clone()
    }

    /// Sets the boundary state the next handler for a boundary event will read.
    pub fn set_boundary(&self, json: String) {
        *self
            .boundary
            .lock()
            .expect("the boundary mutex is never poisoned") = json;
    }

    /// The boundary state for the handler in flight, as JSON text.
    #[must_use]
    pub fn boundary(&self) -> String {
        self.boundary
            .lock()
            .expect("the boundary mutex is never poisoned")
            .clone()
    }

    /// The event names the prelude offers through `api.events.all()`.
    ///
    /// The contract's own list, so an extension validating a name cannot disagree with the host.
    fn event_names(&self) -> Vec<String> {
        crate::extensions::js::engine::EVENT_TAGS
            .iter()
            .map(|tag| (*tag).to_owned())
            .collect()
    }

    /// Installs `__host` into the context, attributing every registration to `owner`.
    ///
    /// Every method is a plain closure over the bridge; rquickjs owns them for the context's lifetime,
    /// so the bridge must outlive the context. That is why it is an `Arc` the loader keeps.
    ///
    /// `owner` is the extension's path: one bridge is shared by every extension of a runner, so a
    /// registration that named only itself could not be attributed to the extension that made it. The
    /// closures capture the path rather than reading it from shared state, because two extensions load
    /// on two threads and a "current extension" field would be a race.
    pub fn install(self: &Arc<Self>, ctx: Ctx<'_>, owner: &str) -> JsResult<()> {
        let host = Object::new(ctx.clone())?;
        let extension_path = owner.to_owned();

        let bridge = Arc::clone(self);
        host.set(
            "cwd",
            Function::new(ctx.clone(), move || {
                bridge.cwd.lock().map(|cwd| cwd.clone()).unwrap_or_default()
            })?,
        )?;

        let bridge = Arc::clone(self);
        host.set(
            "mode",
            Function::new(ctx.clone(), move || {
                bridge
                    .mode
                    .lock()
                    .map(|mode| mode.clone())
                    .unwrap_or_default()
            })?,
        )?;

        let bridge = Arc::clone(self);
        host.set(
            "isIdle",
            Function::new(ctx.clone(), move || bridge.idle.load(Ordering::SeqCst))?,
        )?;

        let bridge = Arc::clone(self);
        host.set(
            "isProjectTrusted",
            Function::new(ctx.clone(), move || {
                bridge.project_trusted.load(Ordering::SeqCst)
            })?,
        )?;

        let bridge = Arc::clone(self);
        host.set("hasPendingMessages", Function::new(ctx.clone(), || false)?)?;
        let _ = &bridge;

        // The two members that make a timer and a child process possible.
        //
        // An extension runs on its own thread with no event loop, so both are blocking calls into the
        // host from the script's point of view: the sleep is a real sleep on that thread, and a child
        // is run to completion and its whole output is handed back at once. The engine pumps timers and
        // child events between QuickJS jobs, so a handler that awaits either still settles.
        let bridge = Arc::clone(self);
        host.set(
            "sleep",
            Function::new(ctx.clone(), move |milliseconds: u32| {
                let _ = &bridge;
                // A single sleep is bounded: a handler asking for an hour would otherwise hang the
                // extension's thread with no way for the host to notice.
                std::thread::sleep(std::time::Duration::from_millis(u64::from(
                    milliseconds.min(MAX_SLEEP_MS),
                )));
            })?,
        )?;

        let bridge = Arc::clone(self);
        host.set(
            "runProcess",
            Function::new(
                ctx.clone(),
                move |command: String, args_json: String, stdin_text: Option<String>| {
                    let _ = &bridge;
                    run_process(&command, &args_json, stdin_text.as_deref())
                },
            )?,
        )?;

        let bridge = Arc::clone(self);
        host.set(
            "getThinkingLevel",
            Function::new(ctx.clone(), move || bridge.thinking_level.clone())?,
        )?;

        let bridge = Arc::clone(self);
        host.set(
            "setThinkingLevel",
            Function::new(ctx.clone(), move |level: String| {
                let _ = &bridge;
                let _ = level;
            })?,
        )?;

        // Registration reporting: the only channel by which a diagnostic learns what an extension
        // registered. It never fails, because a refused report must not refuse the registration.
        let bridge = Arc::clone(self);
        host.set(
            "register",
            Function::new(ctx.clone(), move |kind: String, name: String| {
                bridge
                    .registrations
                    .lock()
                    .expect("the registration mutex is never poisoned")
                    .push((kind, name));
            })?,
        )?;

        let bridge = Arc::clone(self);
        host.set(
            "eventNames",
            Function::new(ctx.clone(), move || bridge.event_names())?,
        )?;

        // Reads the host does hold, returned as `null` where this build has nothing: an extension
        // checking `if (usage)` behaves as dpi documents, rather than seeing a fabricated value.
        // Returns JSON text rather than a JS object: a Rust closure that returns a QuickJS value leaves
        // a GC reference alive when the runtime is freed, which trips QuickJS's own teardown assertion.
        // Text crosses the boundary and the prelude parses it, which costs one `JSON.parse` per read.
        host.set(
            "getSettings",
            Function::new(ctx.clone(), || "{}".to_owned())?,
        )?;
        host.set(
            "getActiveTools",
            Function::new(ctx.clone(), Vec::<String>::new)?,
        )?;
        host.set(
            "setActiveTools",
            Function::new(ctx.clone(), |_: Vec<String>| {})?,
        )?;
        host.set(
            "getAllTools",
            Function::new(ctx.clone(), Vec::<String>::new)?,
        )?;
        host.set("getMcpServers", {
            // Text, not a `Vec<String>`: the closure must not hand a QuickJS value back, and the
            // prelude parses the list. See `HostBridge::mcp_servers_json`.
            let bridge = Arc::clone(self);
            Function::new(ctx.clone(), move || bridge.mcp_servers_json())
        }?)?;
        // `dpi.registerMcpServer(name, config)`: the validated-on-the-host side of the call. The
        // config crosses as text because it is data the host validates and stores; the owner is this
        // VM's, which is the extension that owns the server.
        let bridge = Arc::clone(self);
        let owner = extension_path.clone();
        host.set(
            "mcpServer",
            Function::new(ctx.clone(), move |name: String, config: String| {
                bridge.queue_mcp_server_request(McpServerRequest::Register {
                    name,
                    config,
                    owner: owner.clone(),
                });
            })?,
        )?;
        let bridge = Arc::clone(self);
        let owner = extension_path.clone();
        host.set(
            "unregisterMcpServer",
            Function::new(ctx.clone(), move |name: String| {
                bridge.queue_mcp_server_request(McpServerRequest::Unregister {
                    name,
                    owner: owner.clone(),
                });
            })?,
        )?;
        host.set(
            "getContextUsage",
            Function::new(ctx.clone(), || "null".to_owned())?,
        )?;
        host.set("getSystemPrompt", Function::new(ctx.clone(), String::new)?)?;
        // The session view `ctx.sessionManager` reads. The id, file and transcript come from the
        // session itself when a host has bound one; a bridge with nothing bound answers the
        // dispatch's own view and an empty transcript, which is what a runner with no session has.
        let bridge = Arc::clone(self);
        host.set(
            "sessionId",
            Function::new(ctx.clone(), move || {
                bridge
                    .session_access()
                    .map_or_else(|| bridge.session_id(), |access| access.session_id())
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "sessionFile",
            Function::new(ctx.clone(), move || {
                bridge
                    .session_access()
                    .and_then(|access| access.session_file())
                    .or_else(|| {
                        let file = bridge.session_file();
                        (!file.is_empty()).then_some(file)
                    })
                    .unwrap_or_default()
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "currentModel",
            Function::new(ctx.clone(), move || bridge.current_model())?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "sessionEntries",
            Function::new(ctx.clone(), move || {
                bridge
                    .session_access()
                    .map_or_else(|| "[]".to_owned(), |access| access.entries_json())
            })?,
        )?;
        // `ctx.sessionManager.buildSessionProjection()`, the conversation a request is built from.
        let bridge = Arc::clone(self);
        host.set(
            "sessionProjection",
            Function::new(ctx.clone(), move || {
                bridge
                    .session_access()
                    .map_or_else(|| "null".to_owned(), |access| access.projection_json())
            })?,
        )?;
        // `ctx.appendEntry(customType, data)`: the write half of the transcript, answered by the
        // session's own manager so the entry is on the branch the next `getEntries` reads.
        let bridge = Arc::clone(self);
        host.set(
            "appendEntry",
            Function::new(
                ctx.clone(),
                move |custom_type: String, data: Option<String>| -> String {
                    let Some(access) = bridge.session_access() else {
                        return failure_envelope(
                            "the host has no session bound, so there is nothing to append to",
                        );
                    };
                    let parsed = match data.as_deref().map(serde_json::from_str::<Json>) {
                        None => Ok(None),
                        Some(Ok(value)) => Ok(Some(value)),
                        Some(Err(error)) => Err(error),
                    };
                    match parsed {
                        Ok(value) => {
                            json!({ "ok": true, "value": access.append_entry(&custom_type, value) })
                                .to_string()
                        }
                        Err(error) => {
                            failure_envelope(&format!("appendEntry: data was not JSON: {error}"))
                        }
                    }
                },
            )?,
        )?;
        // `ctx.sendMessage(message)`: an extension-injected message, which reaches the model as a
        // custom turn and the transcript as a `custom_message` entry.
        let bridge = Arc::clone(self);
        host.set(
            "appendCustomMessage",
            Function::new(
                ctx.clone(),
                move |custom_type: String,
                 content: String,
                 display: bool,
                 details: Option<String>| -> String {
                    let Some(access) = bridge.session_access() else {
                        return failure_envelope(
                            "the host has no session bound, so there is nothing to append to",
                        );
                    };
                    let content: Json = match serde_json::from_str(&content) {
                        Ok(value) => value,
                        Err(error) => {
                            return failure_envelope(&format!(
                                "sendMessage: content was not JSON: {error}"
                            ));
                        }
                    };
                    let details = match details.as_deref().map(serde_json::from_str::<Json>) {
                        None => None,
                        Some(Ok(value)) => Some(value),
                        Some(Err(error)) => {
                            return failure_envelope(&format!(
                                "sendMessage: details was not JSON: {error}"
                            ));
                        }
                    };
                    json!({
                        "ok": true,
                        "value": access.append_custom_message(&custom_type, &content, display, details),
                    })
                    .to_string()
                },
            )?,
        )?;
        // `ctx.setLabel(entryId, label)` and `ctx.getSessionName()` / `ctx.setSessionName(name)`.
        let bridge = Arc::clone(self);
        host.set(
            "setLabel",
            Function::new(
                ctx.clone(),
                move |entry_id: String, label: String| -> String {
                    let Some(access) = bridge.session_access() else {
                        return failure_envelope("the host has no session bound");
                    };
                    json!({ "ok": true, "value": access.append_label(&entry_id, &label) })
                        .to_string()
                },
            )?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "setSessionName",
            Function::new(ctx.clone(), move |name: String| -> String {
                let Some(access) = bridge.session_access() else {
                    return failure_envelope("the host has no session bound");
                };
                access.set_session_name(&name);
                json!({ "ok": true }).to_string()
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "getSessionName",
            Function::new(ctx.clone(), move || -> String {
                bridge
                    .session_access()
                    .and_then(|access| access.session_name())
                    .map_or_else(|| "null".to_owned(), |name| Json::String(name).to_string())
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "customMessageText",
            Function::new(ctx.clone(), move |id: String| -> String {
                bridge
                    .session_access()
                    .and_then(|access| access.custom_message_text(&id))
                    .map_or_else(|| "null".to_owned(), |text| Json::String(text).to_string())
            })?,
        )?;
        // `ctx.modelRegistry.hasConfiguredAuth(model)` / `.complete(model, request, options)`.
        //
        // These are the two members an extension makes its own model call with: a reviewer,
        // classifier or summariser passes the context it wants sent, so neither needs the session's
        // transcript. The call blocks the extension's own thread while the transport runs, which is
        // what awaiting the original's promise means from inside one handler.
        let bridge = Arc::clone(self);
        host.set(
            "modelHasConfiguredAuth",
            Function::new(ctx.clone(), move |model: String| -> bool {
                bridge
                    .models()
                    .is_some_and(|access| match serde_json::from_str::<Json>(&model) {
                        Ok(model) => access.has_configured_auth(&model),
                        Err(_) => false,
                    })
            })?,
        )?;
        // `ctx.modelRegistry.find(provider, id)` / `getModels(provider)` / `list()`: the runtime's
        // own catalog, so an extension that looks a model up - `dpi-commandcode-provider` does, at
        // session start, to rebind a stale selection to its registered transport - sees the model
        // the session would dispatch, `api` member included.
        let bridge = Arc::clone(self);
        host.set(
            "modelFind",
            Function::new(ctx.clone(), move |provider: String, id: String| -> String {
                let Some(access) = bridge.models() else {
                    return failure_envelope(
                        "the host has no model runtime bound, so its catalog is not readable",
                    );
                };
                crate::extensions::js::ai_stream::find(access.as_ref(), &provider, &id)
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "modelList",
            Function::new(ctx.clone(), move |provider: Option<String>| -> String {
                let Some(access) = bridge.models() else {
                    return failure_envelope(
                        "the host has no model runtime bound, so its catalog is not readable",
                    );
                };
                crate::extensions::js::ai_stream::models(access.as_ref(), provider.as_deref())
            })?,
        )?;
        // `@earendil-works/pi-ai`'s `stream`/`streamSimple`: api dispatch onto the host's own
        // adapters, answered with the events the adapter produced. The request descends as one
        // JSON blob because the four arguments (`kind`, model, context, options) are the original's
        // call shape and none of them is a function the boundary could carry.
        let bridge = Arc::clone(self);
        host.set(
            "aiStream",
            Function::new(ctx.clone(), move |request: String| -> String {
                let Some(access) = bridge.models() else {
                    return failure_envelope(
                        "the host has no model runtime bound, so there is no transport to stream through",
                    );
                };
                crate::extensions::js::ai_stream::stream(access.as_ref(), &request)
            })?,
        )?;
        // The incremental form: start the adapter on its own thread and poll what it has produced.
        // `start` answers an id at once, so the extension's `streamSimple` returns a real stream
        // instead of a promise that resolves when the whole response has arrived.
        let bridge = Arc::clone(self);
        host.set(
            "aiStreamStart",
            Function::new(ctx.clone(), move |request: String| -> String {
                let Some(access) = bridge.models() else {
                    return failure_envelope(
                        "the host has no model runtime bound, so there is no transport to stream through",
                    );
                };
                crate::extensions::js::ai_stream::start(access, &request)
            })?,
        )?;
        host.set(
            "aiStreamPoll",
            Function::new(ctx.clone(), move |id: f64| -> String {
                crate::extensions::js::ai_stream::poll(id.max(0.0) as u64)
            })?,
        )?;
        host.set(
            "aiStreamEnd",
            Function::new(ctx.clone(), move |id: f64| -> String {
                crate::extensions::js::ai_stream::end(id.max(0.0) as u64)
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "modelComplete",
            Function::new(
                ctx.clone(),
                move |model: String, request: String, options: Option<String>| -> String {
                    let Some(access) = bridge.models() else {
                        return failure_envelope(
                            "the host has no model runtime bound, so there is nothing to complete with",
                        );
                    };
                    let parse = |text: &str, what: &str| -> Result<Json, String> {
                        serde_json::from_str(text)
                            .map_err(|error| format!("{what} was not JSON: {error}"))
                    };
                    let outcome = parse(&model, "model").and_then(|model| {
                        let request = parse(&request, "request")?;
                        let options = match options.as_deref() {
                            None => None,
                            Some(text) => Some(parse(text, "options")?),
                        };
                        access.complete(&model, &request, options)
                    });
                    match outcome {
                        Ok(message) => json!({ "ok": true, "value": message }).to_string(),
                        Err(message) => failure_envelope(&message),
                    }
                },
            )?,
        )?;
        // `ctx.ui.notify`: the host is where it lands, and a UI mode drains it.
        let bridge = Arc::clone(self);
        host.set(
            "notify",
            Function::new(
                ctx.clone(),
                move |message: String, level: Option<String>| {
                    bridge.notify(message, level.unwrap_or_default());
                },
            )?,
        )?;
        // `ctx.hasUI` is the mode's answer, as dpi's is: the TUI and the RPC server can show a dialog
        // and the other two cannot, which is what an extension guards on.
        let bridge = Arc::clone(self);
        host.set(
            "hasUI",
            Function::new(ctx.clone(), move || {
                bridge
                    .mode
                    .lock()
                    .map(|mode| matches!(mode.as_str(), "tui" | "rpc"))
                    .unwrap_or(false)
            })?,
        )?;
        // The Node surface extensions import: the file system, the home and temp directories, entropy.
        crate::extensions::js::modules::install_native(&ctx, &host)?;
        // The built-in tools an extension may create for itself, `createBashTool` and its siblings.
        crate::extensions::js::tool_bridge::install(&ctx, &host)?;
        // `undefined` is not JSON, so a missing flag answers the empty string and the prelude turns it
        // into `undefined`.
        let bridge = Arc::clone(self);
        host.set(
            "getFlag",
            Function::new(ctx.clone(), move |name: String| bridge.flag_value(&name))?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "setFlag",
            Function::new(ctx.clone(), move |name: String, value: String| {
                bridge.set_flag(name, value);
            })?,
        )?;

        // Registrations that need host work are queued: calling them from an extension's thread must
        // not block, and `bindCore` drains the queues once the host can install them.
        let bridge = Arc::clone(self);
        let owner = extension_path.clone();
        host.set(
            "command",
            Function::new(ctx.clone(), move |name: String, options: String| {
                let description = serde_json::from_str::<Json>(&options)
                    .ok()
                    .and_then(|options| {
                        options
                            .get("description")
                            .and_then(Json::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_default();
                bridge.register_command(owner.clone(), name, description);
            })?,
        )?;
        let bridge = Arc::clone(self);
        let owner = extension_path.clone();
        host.set(
            "registerTool",
            Function::new(ctx.clone(), move |description: String| {
                bridge.register_tool(owner.clone(), &description);
            })?,
        )?;
        let bridge = Arc::clone(self);
        let owner = extension_path.clone();
        host.set(
            "flag",
            Function::new(ctx.clone(), move |name: String, options: String| {
                let options = serde_json::from_str::<Json>(&options).unwrap_or(Json::Null);
                let description = options
                    .get("description")
                    .and_then(Json::as_str)
                    .map(str::to_owned);
                let kind = FlagKind::parse(options.get("type"), options.get("default"));
                let default = options
                    .get("default")
                    .cloned()
                    .filter(|value| !value.is_null())
                    .map(|value| value.to_string());
                bridge.register_flag(owner.clone(), name, description, kind, default);
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "provider",
            Function::new(ctx.clone(), move |name: String, config: String| {
                bridge
                    .providers
                    .lock()
                    .expect("the provider mutex is never poisoned")
                    .push(ProviderRegistration { name, config });
            })?,
        )?;
        // One event of a provider member that streams. The prelude calls this as
        // `__callProviderStream` drains the extension's own stream, so the events cross while the
        // member is still running rather than as one answer at the end.
        let bridge = Arc::clone(self);
        host.set(
            "providerStreamEmit",
            Function::new(ctx.clone(), move |token: f64, event: String| {
                if token >= 0.0 {
                    bridge.emit_provider_stream(token as u64, &event);
                }
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "virtualModel",
            Function::new(ctx.clone(), move |definition: String| {
                bridge
                    .virtual_models
                    .lock()
                    .expect("the virtual model mutex is never poisoned")
                    .push(definition);
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "boundary",
            Function::new(ctx.clone(), move || bridge.boundary()),
        )?;

        // Commands the extension asks the host to perform are queued, never run here.
        let bridge = Arc::clone(self);
        host.set(
            "abort",
            Function::new(ctx.clone(), move || {
                bridge.aborted.store(true, Ordering::SeqCst);
            })?,
        )?;
        // `ctx.signal.aborted`. Read rather than pushed: the extension's thread has no event loop to
        // deliver an `abort` event through, and a handler that polls the flag sees the same answer the
        // original's `AbortSignal` carries.
        let bridge = Arc::clone(self);
        host.set(
            "isAborted",
            Function::new(ctx.clone(), move || bridge.aborted.load(Ordering::SeqCst))?,
        )?;
        host.set("shutdown", Function::new(ctx.clone(), || {})?)?;
        host.set("compact", Function::new(ctx.clone(), |_: Value<'_>| {})?)?;
        // `dpi.sendUserMessage(content, options)`: a user turn, on the session's own prompt path.
        //
        // The future is handed to the host's runtime by the session handle and this answers at
        // once, which is what the original's fire-and-forget `void this.sendUserMessage()` does.
        // The envelope therefore reports only whether a turn *started*; a failure after that is
        // recorded on the handle for the host to drain, the way the original reports it through
        // `runner.emitError({ event: "send_user_message" })`.
        let bridge = Arc::clone(self);
        host.set(
            "sendUserMessage",
            Function::new(
                ctx.clone(),
                move |content: String, options: Option<String>| -> String {
                    let content: Json = match serde_json::from_str(&content) {
                        Ok(value) => value,
                        Err(error) => {
                            return failure_envelope(&format!(
                                "sendUserMessage: content was not JSON: {error}"
                            ));
                        }
                    };
                    let options = match options.as_deref().map(serde_json::from_str::<Json>) {
                        None => None,
                        Some(Ok(value)) => Some(value),
                        Some(Err(error)) => {
                            return failure_envelope(&format!(
                                "sendUserMessage: options were not JSON: {error}"
                            ));
                        }
                    };
                    let deliver_as = options
                        .as_ref()
                        .and_then(|options| options.get("deliverAs"))
                        .and_then(Json::as_str);
                    let expand = options
                        .as_ref()
                        .and_then(|options| options.get("expandPromptTemplates"))
                        .and_then(Json::as_bool)
                        .unwrap_or(false);
                    let Some(access) = bridge.session_access() else {
                        return failure_envelope(
                            "sendUserMessage: the host has no session bound, so there is no turn to start",
                        );
                    };
                    match access.send_user_message(&content, deliver_as, expand) {
                        Ok(()) => json!({ "ok": true }).to_string(),
                        Err(message) => failure_envelope(&message),
                    }
                },
            )?,
        )?;
        // `pi.setModel(model)`: switch the session's model. `false` is the original's answer when the
        // provider has no auth, which is a refusal rather than a failure.
        let bridge = Arc::clone(self);
        host.set(
            "setModel",
            Function::new(ctx.clone(), move |model: String| -> String {
                let model: Json = match serde_json::from_str(&model) {
                    Ok(value) => value,
                    Err(error) => {
                        return failure_envelope(&format!("setModel: model was not JSON: {error}"));
                    }
                };
                let Some(access) = bridge.session_access() else {
                    return failure_envelope("setModel: the host has no session bound");
                };
                match access.set_model(&model) {
                    Ok(applied) => json!({ "ok": true, "value": applied }).to_string(),
                    Err(message) => failure_envelope(&message),
                }
            })?,
        )?;
        // `dpi.unregisterProvider(name)` / `dpi.unregisterVirtualModel(provider, id)`: the two
        // removals that pair with `registerProvider` and `registerVirtualModel`. They go to the same
        // runtime catalog the registrations land in, so the effect is the original's: the models stop
        // being selectable.
        let bridge = Arc::clone(self);
        host.set(
            "unregisterProvider",
            Function::new(ctx.clone(), move |name: String| -> String {
                let Some(models) = bridge.models() else {
                    return failure_envelope(
                        "unregisterProvider: the host has no model runtime bound, so there is no \
                         catalog to remove it from",
                    );
                };
                models.unregister_provider(&name);
                json!({ "ok": true }).to_string()
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "unregisterVirtualModel",
            Function::new(ctx.clone(), move |provider: String, id: String| -> String {
                let Some(models) = bridge.models() else {
                    return failure_envelope(
                        "unregisterVirtualModel: the host has no model runtime bound, so there is no \
                         catalog to remove it from",
                    );
                };
                models.unregister_virtual_model(&provider, &id);
                json!({ "ok": true }).to_string()
            })?,
        )?;
        // `dpi-ai`'s static catalog reads: `getModel`/`getModels` in the extension view are
        // `compat.ts`'s builtin-catalog helpers (`getBuiltinModel` and friends), and `getProviders`
        // lists the generated table. An extension that asks for a model's limits or its provider's
        // name gets the same answer the original's `getBuiltinModel` gives, without a session.
        host.set(
            "modelCatalog",
            Function::new(ctx.clone(), move |provider: String| -> String {
                let models = dpi_ai::providers_all::get_all_builtin_models(&provider);
                serde_json::to_string(&models).unwrap_or_else(|_| "[]".to_owned())
            })?,
        )?;
        host.set(
            "providerCatalog",
            Function::new(ctx.clone(), move || -> String {
                let entries: Vec<Json> = dpi_ai::providers_all::get_builtin_providers()
                    .iter()
                    .map(|id| {
                        let name = dpi_ai::providers_all::provider_spec(id)
                            .map_or_else(|| (*id).to_owned(), |spec| spec.name.to_owned());
                        json!({ "id": id, "name": name })
                    })
                    .collect();
                serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_owned())
            })?,
        )?;
        // `ctx.scopedModels`: the session's live `--models` cycle list, read per access.
        let bridge = Arc::clone(self);
        host.set(
            "scopedModels",
            Function::new(ctx.clone(), move || -> String {
                bridge
                    .session_access()
                    .map_or_else(|| "[]".to_owned(), |access| access.scoped_models_json())
            })?,
        )?;
        // `ctx.ui.getAllThemes()` / `getTheme(name)` / `setTheme(name)`.
        //
        // dpi's headless UI context answers `[]`, `undefined` and `{ success: false, error: "UI not
        // available" }`; a mode with a UI answers the live theme registry. The switch applies through
        // the process-wide active theme - the same object every component reads - persists through
        // the session's settings, and stamps a render request so the mode repaints.
        let bridge = Arc::clone(self);
        host.set(
            "uiThemes",
            Function::new(ctx.clone(), move || -> String {
                if !bridge.has_ui() {
                    return "[]".to_owned();
                }
                let themes: Vec<Json> =
                    crate::modes::interactive::theme::theme::get_available_themes_with_paths()
                        .into_iter()
                        .map(|info| match info.path {
                            Some(path) => json!({ "name": info.name, "path": path }),
                            None => json!({ "name": info.name }),
                        })
                        .collect();
                Json::Array(themes).to_string()
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "uiTheme",
            Function::new(ctx.clone(), move |name: String| -> String {
                if !bridge.has_ui() {
                    return Json::Null.to_string();
                }
                match crate::modes::interactive::theme::theme::get_theme_by_name(&name) {
                    Some(theme) => theme_json(&theme).to_string(),
                    None => Json::Null.to_string(),
                }
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "uiSetTheme",
            Function::new(ctx.clone(), move |name: String| -> String {
                if !bridge.has_ui() {
                    return json!({ "success": false, "error": "UI not available" }).to_string();
                }
                let result = crate::modes::interactive::theme::theme::set_theme(&name, true);
                if result.success {
                    // Persisted only on success, which is the original's order: a name that did not
                    // load is not written to the settings file.
                    if let Some(access) = bridge.session_access() {
                        let _ = access.set_theme_setting(&name);
                    }
                    bridge.ui_set("theme", "", &name);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|elapsed| elapsed.as_millis())
                        .unwrap_or_default();
                    bridge.ui_set("renderRequest", "", &now.to_string());
                }
                json!({ "success": result.success, "error": result.error }).to_string()
            })?,
        )?;
        host.set(
            "setLabel",
            Function::new(ctx.clone(), |_: Option<String>| {})?,
        )?;

        let bridge = Arc::clone(self);
        host.set(
            "exec",
            Function::new(ctx.clone(), move |request: String| -> String {
                let cwd = bridge.cwd.lock().map(|cwd| cwd.clone()).unwrap_or_default();
                let command = serde_json::from_str::<Json>(&request)
                    .ok()
                    .and_then(|request| {
                        request
                            .get("command")
                            .and_then(Json::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_default();
                bridge
                    .exec_requests
                    .lock()
                    .expect("the exec mutex is never poisoned")
                    .push(command);
                exec_process(&request, &cwd)
            })?,
        )?;

        // `child_process.spawn`: the child starts here and its stdio arrives through the pump, so a
        // long-lived child does not block the extension's thread.
        let bridge = Arc::clone(self);
        host.set(
            "spawn",
            Function::new(
                ctx.clone(),
                move |command: String, args: String, cwd: Option<String>| -> String {
                    let args: Vec<String> = serde_json::from_str(&args).unwrap_or_default();
                    match bridge.spawn_child(&command, &args, cwd.as_deref()) {
                        Ok(id) => serde_json::json!({ "ok": true, "value": id }).to_string(),
                        Err(message) => {
                            serde_json::json!({ "ok": false, "message": message }).to_string()
                        }
                    }
                },
            )?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "childEvents",
            Function::new(ctx.clone(), move || -> String {
                bridge.take_child_events()
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "childWrite",
            Function::new(ctx.clone(), move |id: f64, text: String| {
                bridge.child_write(id as u64, &text);
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "childEnd",
            Function::new(ctx.clone(), move |id: f64| {
                bridge.child_end(id as u64);
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "childKill",
            Function::new(ctx.clone(), move |id: f64| -> bool {
                bridge.child_kill(id as u64)
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "hasChildren",
            Function::new(ctx.clone(), move || bridge.has_children())?,
        )?;

        // `fs.watch`: the watcher starts here — its thread polls the path — and its events arrive
        // through the pump, exactly as a child's stdio does. An extension gets an id immediately and
        // an `FSWatcher` on the JavaScript side; a path that cannot be watched is a refusal with the
        // `code` Node's own throw carries.
        let bridge = Arc::clone(self);
        let watch_owner = extension_path.clone();
        host.set(
            "watch",
            Function::new(
                ctx.clone(),
                move |path: String, recursive: bool| -> String {
                    match bridge.start_watch(&watch_owner, &path, recursive) {
                        Ok(id) => json!({ "ok": true, "value": id }).to_string(),
                        Err((code, message)) => {
                            json!({ "ok": false, "code": code, "message": message }).to_string()
                        }
                    }
                },
            )?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "watchClose",
            Function::new(ctx.clone(), move |id: f64| -> bool {
                bridge.close_watch(id as u64)
            })?,
        )?;
        let bridge = Arc::clone(self);
        let watch_owner_events = extension_path.clone();
        host.set(
            "watchEvents",
            Function::new(ctx.clone(), move || -> String {
                bridge.take_watch_events(&watch_owner_events)
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "watchRevision",
            Function::new(ctx.clone(), move |path: String| -> String {
                bridge.watch_revision(&path)
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "watchCount",
            Function::new(ctx.clone(), move || -> u32 {
                u32::try_from(bridge.watch_count()).unwrap_or(u32::MAX)
            })?,
        )?;

        // `ctx.ui` state and dialogs. The setters record; the dialogs ask the host, which answers
        // with the user's choice or the cancel answer.
        let bridge = Arc::clone(self);
        host.set(
            "uiSet",
            Function::new(
                ctx.clone(),
                move |kind: String, name: String, value: String| {
                    bridge.ui_set(&kind, &name, &value);
                },
            )?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "uiGet",
            Function::new(ctx.clone(), move |kind: String, name: String| -> String {
                bridge.ui_get(&kind, &name)
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "uiDialog",
            Function::new(
                ctx.clone(),
                move |kind: String, request: String| -> String {
                    bridge.ui_dialog(&kind, &request)
                },
            )?,
        )?;
        host.set(
            "uiTerminalInputSubscribe",
            Function::new(ctx.clone(), |_: u32| {})?,
        )?;
        host.set(
            "uiTerminalInputUnsubscribe",
            Function::new(ctx.clone(), |_: u32| {})?,
        )?;

        // `api.events`: the extension bus. Each call names a channel; the handler itself stays in the
        // prelude's table, addressed by a token, because a function is not a value this boundary can
        // carry.
        let bus_owner = extension_path.clone();
        let bridge = Arc::clone(self);
        host.set(
            "eventsSubscribe",
            Function::new(ctx.clone(), move |channel: String, token: u32| {
                bridge.events_subscribe(&bus_owner, &channel, u64::from(token));
            })?,
        )?;
        let bus_owner = extension_path.clone();
        let bridge = Arc::clone(self);
        host.set(
            "eventsUnsubscribe",
            Function::new(ctx.clone(), move |channel: String, token: u32| {
                bridge.events_unsubscribe(&bus_owner, &channel, u64::from(token));
            })?,
        )?;
        let bridge = Arc::clone(self);
        host.set(
            "eventsEmit",
            Function::new(ctx.clone(), move |channel: String, payload: String| {
                bridge.events_emit(&channel, &payload);
            })?,
        )?;

        // The TUI's text kernel, for the `@earendil-works/pi-tui` surface an extension imports.
        //
        // Width measurement, truncation and wrapping are the one part of that package whose answer
        // must be *byte-identical* to what the renderer draws - a component that measured a string
        // with a different width table would paint the wrong number of columns. The port already has
        // those three in `dpi-tui`, verified against the original's own oracles, so the extension side
        // calls them rather than carrying a second implementation in JavaScript.
        host.set(
            "tui",
            Function::new(ctx.clone(), |op: String, args: String| -> String {
                let value = serde_json::from_str::<Json>(&args).unwrap_or(Json::Null);
                let answer = match op.as_str() {
                    "visibleWidth" => {
                        let text = value.get("text").and_then(Json::as_str).unwrap_or_default();
                        Json::from(dpi_tui::width::visible_width(text))
                    }
                    "truncateToWidth" => {
                        let text = value.get("text").and_then(Json::as_str).unwrap_or_default();
                        let max =
                            value.get("maxWidth").and_then(Json::as_u64).unwrap_or(0) as usize;
                        let ellipsis = value
                            .get("ellipsis")
                            .and_then(Json::as_str)
                            .unwrap_or("...");
                        let pad = value.get("pad").and_then(Json::as_bool).unwrap_or(false);
                        Json::from(dpi_tui::transform::truncate_to_width(
                            text, max, ellipsis, pad,
                        ))
                    }
                    "wrapTextWithAnsi" => {
                        let text = value.get("text").and_then(Json::as_str).unwrap_or_default();
                        let width =
                            value.get("width").and_then(Json::as_u64).unwrap_or(80) as usize;
                        Json::Array(
                            dpi_tui::transform::wrap_text_with_ansi(text, width)
                                .into_iter()
                                .map(Json::from)
                                .collect(),
                        )
                    }
                    // A colour token's escape sequences, measured on the live theme by asking it to
                    // style a sentinel: splitting the answer around the sentinel yields exactly the
                    // open and close sequences `Theme::fg`/`Theme::bg` use, dim handling included,
                    // so an extension's `theme.fg(name, text)` paints the same bytes as the port.
                    "themeColor" => {
                        let name = value.get("name").and_then(Json::as_str).unwrap_or_default();
                        let theme = crate::modes::interactive::theme::theme::current_theme();
                        let (fg_open, fg_close) = escape_pair(&theme.fg(name, COLOR_PROBE));
                        let (bg_open, bg_close) = escape_pair(&theme.bg(name, COLOR_PROBE));
                        json!({
                            "fgOpen": fg_open,
                            "fgClose": fg_close,
                            "bgOpen": bg_open,
                            "bgClose": bg_close,
                        })
                    }
                    // The active theme's name, for a renderer that reads `theme.name`.
                    "themeName" => Json::from(
                        crate::modes::interactive::theme::theme::current_theme_name()
                            .unwrap_or_default(),
                    ),
                    // A keybinding's configured keys, joined the way the original's `keyText` joins
                    // them (`ctrl+o`, `escape/ctrl+c`). The table is this thread's; a TUI's own user
                    // bindings are installed on the TUI thread, so a hint shows the defaults.
                    "keyText" => {
                        let binding = value
                            .get("binding")
                            .and_then(Json::as_str)
                            .unwrap_or_default();
                        let manager = dpi_tui::keybindings::get_keybindings();
                        Json::from(format_key_text(&manager.get_keys(binding)))
                    }
                    other => Json::from(format!("unknown tui operation `{other}`")),
                };
                answer.to_string()
            })?,
        )?;

        // `__host.footerData(op)`: the two reads a custom footer's `footerData` provider makes.
        //
        // `getGitBranch()` is the repository the session runs in, which only the host knows; the
        // statuses are the ones `ctx.ui.setStatus` wrote, kept in the bridge's own table. Answering
        // JSON text keeps a QuickJS value from crossing the boundary.
        let bridge = Arc::clone(self);
        host.set(
            "footerData",
            Function::new(ctx.clone(), move |op: String| -> String {
                match op.as_str() {
                    "gitBranch" => match bridge.git_branch() {
                        Some(branch) => Json::from(branch).to_string(),
                        None => Json::Null.to_string(),
                    },
                    // `getExtensionStatuses()` is a `ReadonlyMap<string, string>` in the original, so
                    // the answer is an object of key to text; the prelude turns it back into a Map.
                    "statuses" => {
                        let state = bridge.ui_state();
                        let mut statuses = serde_json::Map::new();
                        for (key, value) in &state {
                            if let Some(name) = key.strip_prefix("status/") {
                                if !value.is_empty() {
                                    statuses.insert(name.to_owned(), Json::from(value.clone()));
                                }
                            }
                        }
                        Json::Object(statuses).to_string()
                    }
                    _ => Json::Null.to_string(),
                }
            })?,
        )?;

        // `__host.uiRender(kind, name, payloadJson, optionsJson)`: run a renderer this extension
        // registered and answer its component tree.
        //
        // The renderer is a closure in this VM, so only this thread can call it: the function reads
        // the prelude's `__runRenderer`, which is the same entry point `Request::UiRender` reaches
        // from the host. Answers `{ tree }` or `{ none: true }`; a failure inside the renderer is a
        // `none` answer, never a thrown error, because dpi falls back to its default row.
        host.set(
            "uiRender",
            Function::new(
                ctx.clone(),
                |ctx: Ctx<'_>,
                 kind: String,
                 name: String,
                 payload: String,
                 options: Option<String>|
                 -> String {
                    let answer = crate::extensions::js::engine::renderer_answer(
                        &ctx,
                        &kind,
                        &name,
                        &payload,
                        options.as_deref().unwrap_or("{}"),
                    );
                    // The prelude parses one JSON text: `{ tree }` for a renderer that answered, or
                    // `{ none: true }` (with the reason) for one that threw, which draws the default
                    // row instead of failing the frame.
                    let value = match answer {
                        Ok(answer) => answer,
                        Err(error) => json!({ "none": true, "error": error }),
                    };
                    serde_json::to_string(&value).unwrap_or_else(|_| "{\"none\":true}".to_owned())
                },
            )?,
        )?;

        // `fetch`, which an extension's JavaScript has no other source for in this engine.
        crate::extensions::js::fetch_bridge::install(&ctx, &host)?;

        ctx.globals().set("__host", host)?;
        Ok(())
    }

    /// Records a diagnostic the prelude raised.
    pub fn push_diagnostic(&self, diagnostic: ApiDiagnostic) {
        self.diagnostics
            .lock()
            .expect("the diagnostics mutex is never poisoned")
            .push(diagnostic);
    }

    /// Counts a call to an unavailable member.
    pub fn note_deferred_call(&self) {
        self.deferred_calls.fetch_add(1, Ordering::SeqCst);
    }
}

/// Runs `dpi.exec` and answers `{ stdout, stderr, code, killed, truncated }`.
///
/// The original's `exec(command, args, options)` spawns without a shell and awaits the process, and its
/// `ExecResult` carries the exit code, the two output streams, and whether dpi stopped the command. This
/// is that call with the same shape: the argument vector crosses as JSON because an argument may carry
/// any byte sequence a shell would reinterpret, and the process is run to completion on the extension's
/// thread, which is the arrangement [`run_process`] already uses for `spawn`.
///
/// Two members are always their resting values: `killed` is false because nothing here stops a running
/// command, and `truncated` is false because no output cap is applied. `options.timeout` and
/// `options.maxBuffer` are therefore not honoured yet - an extension that depends on them gets the
/// command's full output instead of a stopped one.
fn exec_process(request: &str, default_cwd: &str) -> String {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let request = serde_json::from_str::<Json>(request).unwrap_or(Json::Null);
    let command = request
        .get("command")
        .and_then(Json::as_str)
        .unwrap_or_default();
    let args: Vec<String> = request
        .get("args")
        .and_then(Json::as_array)
        .map(|args| {
            args.iter()
                .filter_map(Json::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let cwd = request
        .get("cwd")
        .and_then(Json::as_str)
        .filter(|cwd| !cwd.is_empty())
        .unwrap_or(default_cwd);

    let mut result = Map::new();
    let launched = Command::new(command)
        .args(&args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match launched {
        Ok(child) => child,
        Err(error) => {
            result.insert("stdout".to_owned(), Json::String(String::new()));
            result.insert("stderr".to_owned(), Json::String(error.to_string()));
            // Node's `spawn` refuses a missing binary with `ENOENT` and no exit code; the original's
            // `execCommand` rejects, and a nonzero code with the message on stderr is what a script
            // that only reads `{code, stderr}` can act on.
            result.insert("code".to_owned(), Json::from(127));
            result.insert("killed".to_owned(), Json::Bool(false));
            result.insert("truncated".to_owned(), Json::Bool(false));
            return Json::Object(result).to_string();
        }
    };
    // Both pipes are drained on their own threads: a command that writes more than a pipe buffer holds
    // would otherwise block until killed, because the wait comes before the read.
    let stdout = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = pipe.read_to_end(&mut buffer);
            buffer
        })
    });
    let stderr = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = pipe.read_to_end(&mut buffer);
            buffer
        })
    });
    let status = child.wait();
    let read = |reader: Option<std::thread::JoinHandle<Vec<u8>>>| {
        reader
            .and_then(|reader| reader.join().ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    };
    let stdout = read(stdout);
    let stderr = read(stderr);
    let code = match status {
        // `128 + signal`, as the original reports a signalled command.
        Ok(status) => status
            .code()
            .or_else(|| {
                std::os::unix::process::ExitStatusExt::signal(&status).map(|signal| 128 + signal)
            })
            .unwrap_or(-1),
        Err(_) => -1,
    };
    result.insert("stdout".to_owned(), Json::String(stdout));
    result.insert("stderr".to_owned(), Json::String(stderr));
    result.insert("code".to_owned(), Json::from(code));
    result.insert("killed".to_owned(), Json::Bool(false));
    result.insert("truncated".to_owned(), Json::Bool(false));
    Json::Object(result).to_string()
}

/// A string member of a reported object, or the empty string when it is absent.
/// The longest a single `sleep` may block the extension's thread.
const MAX_SLEEP_MS: u32 = 60_000;

/// The character a colour token is asked to style, so its escape sequences can be recovered.
///
/// NUL appears in no theme's output, and `Theme::fg`/`Theme::bg` wrap the text verbatim, so splitting
/// the answer around it yields the open and close sequences exactly - dim handling included, which a
/// separate table here would have to repeat and could get wrong.
const COLOR_PROBE: &str = "\u{0}";

/// The `(open, close)` escape sequences around a probe character in a styled string.
///
/// A token the theme does not know leaves the text unstyled, which answers `("", "")`: the same as
/// `Theme::fg` answering the text uncoloured.
fn escape_pair(styled: &str) -> (String, String) {
    match styled.split_once(COLOR_PROBE) {
        Some((open, close)) => (open.to_owned(), close.to_owned()),
        None => (String::new(), String::new()),
    }
}

/// Key names joined the way the original's `keyText` joins them: one key, or `a/b` for alternatives.
fn format_key_text(keys: &[dpi_tui::keys::KeyId]) -> String {
    keys.iter()
        .map(dpi_tui::keys::KeyId::as_str)
        .collect::<Vec<_>>()
        .join("/")
}

/// Runs a child process to completion and answers `{status, signal, stdout, stderr, error}`.
///
/// This is `child_process.spawn`'s and `execFile`'s one host call: the extension's thread has no event
/// loop, so the process is run synchronously and its whole output is handed back at once. The engine
/// then delivers it as `data`/`close` (or the `execFile` callback) between QuickJS jobs, which is the
/// order a listener attached after `spawn` expects.
///
/// The envelope a host function refuses with, matching the one `modules.js` unwraps.
///
/// The prelude turns a refused envelope into a thrown `Error` carrying the message, so an extension
/// that appends to a session it does not have learns why rather than silently writing nothing.
fn failure_envelope(message: &str) -> String {
    serde_json::json!({ "ok": false, "message": message }).to_string()
}

/// A theme as the data an extension's `ctx.ui.getTheme(name)` reads.
///
/// The original hands back a `Theme` instance whose members are functions (`fg`, `bg`, `bold`) that
/// paint through the terminal's own colour mode. A function is a VM value this host cannot hand over
/// and the extension already has the raw material it needs, so the colour of every token crosses as
/// hex: `colors` is what `theme.fg("accent", ...)` would paint, named by the same token table.
fn theme_json(theme: &crate::modes::interactive::theme::theme::Theme) -> Json {
    use crate::modes::interactive::theme::theme::ThemeAppearance;
    let colors: Map<String, Json> = theme
        .colors(&crate::modes::interactive::theme::theme::terminal_colors())
        .into_iter()
        .map(|(token, color)| (token, Json::String(dpi_tui::colors::color_to_hex(color))))
        .collect();
    json!({
        "name": theme.name(),
        "path": theme.source_path(),
        "appearance": theme.appearance().map(|appearance| match appearance {
            ThemeAppearance::Dark => "dark",
            ThemeAppearance::Light => "light",
        }),
        "colorMode": match theme.color_mode() {
            dpi_tui::colors::TerminalColorMode::Palette256 => "palette256",
            dpi_tui::colors::TerminalColorMode::Truecolor => "truecolor",
        },
        "colors": Json::Object(colors),
    })
}

/// `args_json` is the argument vector as JSON, because an argument may carry any byte sequence a JSON
/// string can and a shell would reinterpret it: the call never goes through a shell.
fn run_process(command: &str, args_json: &str, stdin_text: Option<&str>) -> String {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let args: Vec<String> = serde_json::from_str(args_json).unwrap_or_default();
    let spawned = Command::new(command)
        .args(&args)
        .stdin(if stdin_text.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();

    let mut result = Map::new();
    match spawned {
        Ok(mut child) => {
            if let Some(text) = stdin_text {
                if let Some(mut stdin) = child.stdin.take() {
                    // A child that exits before reading its input is not an error: `sudo -S -v` may
                    // refuse the password and close the pipe, and the writer then sees `EPIPE`.
                    let _ = stdin.write_all(text.as_bytes());
                }
            }
            match child.wait_with_output() {
                Ok(output) => {
                    result.insert(
                        "status".to_owned(),
                        Json::from(output.status.code().unwrap_or(-1)),
                    );
                    result.insert(
                        "stdout".to_owned(),
                        Json::from(String::from_utf8_lossy(&output.stdout).into_owned()),
                    );
                    result.insert(
                        "stderr".to_owned(),
                        Json::from(String::from_utf8_lossy(&output.stderr).into_owned()),
                    );
                    if let Some(signal) = exit_signal(&output.status) {
                        result.insert("signal".to_owned(), Json::from(signal));
                    }
                }
                Err(error) => {
                    result.insert("error".to_owned(), Json::from(error_kind(&error)));
                    result.insert("message".to_owned(), Json::from(error.to_string()));
                }
            }
        }
        Err(error) => {
            // The launch itself failed: `execFile` on a missing binary is an `ENOENT` error, and that
            // is what an extension branches on.
            result.insert("error".to_owned(), Json::from(error_kind(&error)));
            result.insert("message".to_owned(), Json::from(error.to_string()));
        }
    }
    Json::Object(result).to_string()
}

/// The Node error code for a failed launch, which is what an extension matches on.
fn error_kind(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::NotFound => "ENOENT",
        std::io::ErrorKind::PermissionDenied => "EACCES",
        _ => "EIO",
    }
}

/// The signal a child died from, as Node's `signal` member spells it.
fn exit_signal(status: &std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    status.signal().map(|signal| match signal {
        2 => "SIGINT".to_owned(),
        9 => "SIGKILL".to_owned(),
        15 => "SIGTERM".to_owned(),
        other => format!("SIG{other}"),
    })
}

/// A string member of a reported object, or the empty string when it is absent.
fn text(object: &Json, member: &str) -> String {
    object
        .get(member)
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// One thing wrong with an extension's use of the API, reported rather than swallowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiDiagnostic {
    /// The extension's name.
    pub extension: String,
    /// The member that was called.
    pub member: String,
    /// Why it could not work.
    pub reason: String,
}

/// A member of dpi's `ExtensionAPI` that this build cannot honour, and why.
///
/// Listed as data so `api.rs` and the tests agree on the set, and so a report can enumerate what is
/// missing rather than an extension discovering it member by member.
pub const DEFERRED_MEMBERS: &[DeferredMember] = &[
    DeferredMember {
        member: "unregisterProvider",
        reason: "the host bridge can read the session's models but has no route that changes them",
    },
    DeferredMember {
        member: "setModel",
        reason: "the host bridge can read the session's models but has no route that changes them",
    },
    DeferredMember {
        member: "unregisterVirtualModel",
        reason: "the host bridge can read the session's models but has no route that changes them",
    },
    DeferredMember {
        member: "appendEntry",
        reason: "needs the session's custom-entry store, which the host bridge has no handle to",
    },
];

/// One deferred member and the requirement it is waiting on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeferredMember {
    /// The `api` member's name.
    pub member: &'static str,
    /// What it needs.
    pub reason: &'static str,
}

/// The JSON an extension's settings read returns, which is an empty object for now.
#[must_use]
pub fn empty_settings() -> Json {
    Json::Object(Map::new())
}
