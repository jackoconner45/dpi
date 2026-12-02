// The print/JSON mode host: a live session behind `run_print_mode`'s seams.
//
// `runPrintMode` in the original reads a `CreateAgentSessionRuntimeResult`: the session, its runtime
// and the disposal path. This module supplies exactly that over the ported runtime, so
// `print_mode::run_print_mode` stays the recorded logic and only these three edges are new.
//
// ## What the session wrapper is
//
// [`LivePrintSession`] is a stable handle: it reads `AgentSessionRuntime::session()` on every call
// instead of capturing one session. That matters because the runtime replaces the session behind its
// own lock (`/new`, `/resume`, `/fork`) while `run_print_mode` holds its own copy of the handle. A
// snapshot would leave the run prompting the disposed session; a live handle follows the runtime, and
// the run's local copy keeps working without being swapped.
//
// ## Declared deviations
//
//   * **`bind_extensions` cannot bind a mode or command-context actions.** `ExtensionRuntimeBinding`
//     fixes its [`ExtensionMode`] at construction and the ported runner exposes no
//     `setCommandContextActions`; `AgentSession` therefore has no `bindExtensions`. What that call
//     observably does for print mode - dispatch `session_start`, report unhandled MCP servers, offer
//     extension resource paths - is performed here against the session's extension runtime. The
//     `mode` and `actions` arguments are recorded but have no runtime state to change.
//   * **`set_rebind_session` does not store print mode's callback.** `RebindCallback` borrows the
//     `&dyn PrintHost` for the call, while `AgentSessionRuntime::set_rebind_session` requires a
//     `'static` closure; the two cannot be bridged without `unsafe`, which this crate denies. The
//     callback's effect - re-subscribe the replaced session and bind its extensions - is what
//     [`LivePrintSession`] does when it notices the runtime handed it a new session, so a replacement
//     is honoured without invoking the callback. The runtime hook still exists: it refreshes the
//     wrapper's subscription at the moment of replacement.
//   * **The session header is read from the persisted file.** `SessionStore` (the seam) has no header
//     accessor, so a session with a file reports the header parsed from that file. A persisted session
//     whose file has not been flushed yet - a fresh `--mode json` run - has its header reconstructed
//     from the file name the store writes for it (which embeds the header's timestamp and id) and the
//     store's id and cwd. An in-memory session answers `None`, as the original does when no store
//     header exists.

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use dpi_agent::AgentMessage;
use dpi_ai_core::{ImageContent, JsonValue};

use crate::core::agent_session::AgentSession;
use crate::core::agent_session::config::PromptOptions;
use crate::core::agent_session::events::AgentSessionEvent;
use crate::core::agent_session::seams::SessionStore;
use crate::core::agent_session::{SessionCore, Subscription};
use crate::core::agent_session_runtime::AgentSessionRuntime;
use crate::extensions::{DiscoverReason, ExtensionEvent, SessionStartReason};
use crate::modes::print_mode::{
    ModeOutput, PrintHost, PrintModeOptions, PrintSession, RebindCallback, run_print_mode,
};
use crate::session_manager::{CURRENT_SESSION_VERSION, SessionHeader, iso_timestamp};

/// A listener the session forwards every [`AgentSessionEvent`] to.
type Listener = Arc<dyn Fn(&AgentSessionEvent) + Send + Sync>;

/// Runs print mode over a live runtime and answers the exit code a shell sees.
pub async fn run(runtime: Arc<AgentSessionRuntime>, options: PrintModeOptions) -> u8 {
    let output: Arc<dyn ModeOutput> = Arc::new(crate::modes::print_mode::StdioOutput);
    run_with_output(runtime, options, output).await
}

/// Runs print mode with a caller-supplied output sink, which is what a test records.
pub async fn run_with_output(
    runtime: Arc<AgentSessionRuntime>,
    options: PrintModeOptions,
    output: Arc<dyn ModeOutput>,
) -> u8 {
    let host = LivePrintHost::new(runtime);
    run_print_mode(&host, options, output).await
}

/// The [`PrintHost`] over an [`AgentSessionRuntime`].
///
/// Public because the runtime is the only thing it needs and a caller may drive a replacement (or a
/// test record one) without going through [`run`].
pub struct LivePrintHost {
    runtime: Arc<AgentSessionRuntime>,
    /// The wrapper handed out by every `session()` call. One wrapper for the host's life, so a run
    /// holding it keeps seeing the current session.
    session: Arc<Mutex<Option<Arc<LivePrintSession>>>>,
}

impl LivePrintHost {
    /// A host over `runtime`.
    #[must_use]
    pub fn new(runtime: Arc<AgentSessionRuntime>) -> Self {
        Self {
            runtime,
            session: Arc::new(Mutex::new(None)),
        }
    }
}

#[async_trait]
impl PrintHost for LivePrintHost {
    fn session(&self) -> Arc<dyn PrintSession> {
        let mut slot = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(session) = slot.as_ref() {
            let session: Arc<LivePrintSession> = Arc::clone(session);
            return session;
        }
        let session = Arc::new(LivePrintSession::new(Arc::clone(&self.runtime)));
        *slot = Some(Arc::clone(&session));
        session
    }

    fn set_rebind_session(&self, _callback: Option<RebindCallback<'_>>) {
        // The callback cannot be stored; see the module note. The hook keeps the wrapper's
        // subscription on the replaced session, which is the part a run observes without waiting for
        // the next prompt.
        let slot = Arc::clone(&self.session);
        self.runtime
            .set_rebind_session(Some(Arc::new(move |_session: &AgentSession| {
                if let Some(session) = slot.lock().unwrap_or_else(PoisonError::into_inner).as_ref()
                {
                    session.resubscribe();
                }
            })));
    }

    async fn dispose(&self) {
        self.runtime.dispose().await;
    }
}

/// The session surface print mode drives, read from the runtime on every call.
pub struct LivePrintSession {
    runtime: Arc<AgentSessionRuntime>,
    /// The listener print mode last subscribed. The original unsubscribes before re-subscribing on a
    /// rebind, so a new subscription replaces the old one rather than adding to it.
    listeners: Mutex<Vec<Listener>>,
    /// The session the installed subscription belongs to, and the subscription itself. Kept so a
    /// replacement can be told apart from the session it already subscribed to.
    subscription: Mutex<Option<(Arc<SessionCore>, Subscription)>>,
    /// The mode and actions of the last `bind_extensions`, and the session they were dispatched to.
    binding: tokio::sync::Mutex<Option<Binding>>,
}

/// What `bind_extensions` was asked for, and which session had it.
///
/// The mode and actions are recorded rather than installed: the ported runner has no runtime mode
/// setter and no command-context binding. They stay here so a later layer that adds one has the
/// request already captured, and so the intent of the call is not lost.
struct Binding {
    _mode: &'static str,
    _actions: &'static [&'static str],
    bound_core: Arc<SessionCore>,
}

impl LivePrintSession {
    /// A wrapper over `runtime`, with no listener and no binding yet.
    #[must_use]
    pub fn new(runtime: Arc<AgentSessionRuntime>) -> Self {
        Self {
            runtime,
            listeners: Mutex::new(Vec::new()),
            subscription: Mutex::new(None),
            binding: tokio::sync::Mutex::new(None),
        }
    }

    /// Drops the installed subscription, so the next event read resubscribes.
    fn resubscribe(&self) {
        *self
            .subscription
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        self.ensure_subscription();
    }

    /// Installs the listener on the runtime's current session when it is not the one already
    /// subscribed.
    ///
    /// Identity (`Arc::ptr_eq` on the session core) is the test: the runtime swaps the whole session
    /// on a replacement, so a different core means a new subscription is needed.
    fn ensure_subscription(&self) {
        let session = self.runtime.session();
        let core = session.core();
        {
            let subscription = self
                .subscription
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some((bound, _)) = subscription.as_ref()
                && Arc::ptr_eq(bound, &core)
            {
                return;
            }
        }
        let listeners = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let subscription = session.subscribe(move |event| {
            for listener in &listeners {
                listener(event);
            }
        });
        *self
            .subscription
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((core, subscription));
    }

    /// Re-dispatches `session_start` when the runtime has replaced the bound session.
    async fn ensure_binding(&self) {
        let session = self.runtime.session();
        let core = session.core();
        {
            let mut binding = self.binding.lock().await;
            let Some(binding) = binding.as_mut() else {
                return;
            };
            if Arc::ptr_eq(&binding.bound_core, &core) {
                return;
            }
            binding.bound_core = Arc::clone(&core);
        }
        dispatch_session_start(&session).await;
    }
}

#[async_trait]
impl PrintSession for LivePrintSession {
    fn header(&self) -> Option<JsonValue> {
        self.ensure_subscription();
        session_header(&self.runtime.session())
    }

    fn subscribe(&self, listener: Listener) {
        {
            let mut listeners = self
                .listeners
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            listeners.clear();
            listeners.push(listener);
        }
        // The installed subscription forwards to the listener list captured when it was created, so it
        // has to be rebuilt to reach the new listener.
        *self
            .subscription
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        self.ensure_subscription();
    }

    fn messages(&self) -> Vec<AgentMessage> {
        self.ensure_subscription();
        self.runtime.session().messages()
    }

    async fn bind_extensions(&self, mode: &'static str, actions: &'static [&'static str]) {
        self.ensure_subscription();
        let session = self.runtime.session();
        let core = session.core();
        *self.binding.lock().await = Some(Binding {
            _mode: mode,
            _actions: actions,
            bound_core: Arc::clone(&core),
        });
        dispatch_session_start(&session).await;
    }

    async fn prompt(&self, text: &str, images: &[ImageContent]) {
        self.ensure_subscription();
        self.ensure_binding().await;
        let session = self.runtime.session();
        let options = PromptOptions {
            images: images.to_vec(),
            ..PromptOptions::default()
        };
        // The seam's `prompt` answers `()`, so a refusal cannot reach `run_print_mode`'s `catch`; the
        // original throws and exits 1. Report it rather than dropping it silently.
        if let Err(error) = session.prompt(text, options).await {
            eprintln!("{error}");
        }
    }
}

/// The part of `bindExtensions` this port can perform: `session_start`, MCP reporting and the
/// `resources_discover` offer.
async fn dispatch_session_start(session: &AgentSession) {
    let extensions = Arc::clone(session.extensions());
    let host = session.extension_host();
    let dependencies = session.dependencies();
    let event = ExtensionEvent::SessionStart {
        reason: dependencies.session_start_reason,
        previous_session_file: dependencies.previous_session_file.clone(),
    };
    match extensions.emit(&event, &host).await {
        Ok(_) => {}
        Err(errors) => {
            for error in errors {
                extensions.report_error(error);
            }
        }
    }
    extensions.report_unhandled_mcp_servers();
    if extensions.has_handlers("resources_discover") {
        let reason = if matches!(
            dependencies.session_start_reason,
            SessionStartReason::Reload
        ) {
            DiscoverReason::Reload
        } else {
            DiscoverReason::Startup
        };
        let offered = extensions
            .emit_resources_discover(&dependencies.cwd, reason.as_str(), &host)
            .await;
        // The original applies the offered paths to its loader; the session keeps them as an overlay
        // on its resource provider so the next prompt's snapshot carries them.
        let skills: Vec<String> = offered
            .skill_paths
            .iter()
            .map(|path| path.path.clone())
            .collect();
        let prompts: Vec<String> = offered
            .prompt_paths
            .iter()
            .map(|path| path.path.clone())
            .collect();
        session.core().apply_discovered_resources(&skills, &prompts);
    }
}

/// The persisted session header, or `None` for an in-memory session.
///
/// The store's own header is preferred: once the file exists it is the original's value byte for byte,
/// including `parentSession`. A fresh persisted session has not written its file yet, so its header is
/// rebuilt from the store's id and cwd and the timestamp its file name carries (the store names the
/// file `<ISO timestamp with ':' and '.' replaced by '-'>_<id>.jsonl`). A rebuilt header has no
/// `parentSession`, which is the value a fresh session records: a fork that has a parent has already
/// written its file and takes the read path instead.
fn session_header(session: &AgentSession) -> Option<JsonValue> {
    let store: &Arc<dyn SessionStore> = session.store();
    let file = store.session_file()?;
    if let Ok(Some(header)) = crate::session_manager::read_session_header(
        &file,
        crate::utils::paths::host_path_platform(),
    ) {
        return Some(header.to_json());
    }
    let timestamp = timestamp_from_session_file(&file, &store.session_id())
        .unwrap_or_else(|| iso_timestamp(session.dependencies().clock.now_epoch_ms().get()));
    Some(
        SessionHeader {
            version: Some(CURRENT_SESSION_VERSION),
            id: store.session_id(),
            timestamp,
            cwd: store.cwd(),
            parent_session: None,
        }
        .to_json(),
    )
}

/// The header timestamp a session file's name encodes, when the name follows the store's pattern.
fn timestamp_from_session_file(path: &str, session_id: &str) -> Option<String> {
    let name = path.rsplit('/').next()?;
    let stem = name.strip_suffix(&format!("_{session_id}.jsonl"))?;
    let (date, time) = stem.split_once('T')?;
    let time = time.strip_suffix('Z')?;
    let mut parts = time.split('-');
    let hours = parts.next()?;
    let minutes = parts.next()?;
    let seconds = parts.next()?;
    let millis = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let numeric = |part: &str, digits: usize| {
        part.len() == digits && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    let digits_apart_from_dashes = |part: &str| {
        part.len() == 10
            && part.as_bytes()[4] == b'-'
            && part.as_bytes()[7] == b'-'
            && part
                .bytes()
                .enumerate()
                .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    };
    if !(digits_apart_from_dashes(date)
        && numeric(hours, 2)
        && numeric(minutes, 2)
        && numeric(seconds, 2)
        && numeric(millis, 3))
    {
        return None;
    }
    Some(format!("{date}T{hours}:{minutes}:{seconds}.{millis}Z"))
}
