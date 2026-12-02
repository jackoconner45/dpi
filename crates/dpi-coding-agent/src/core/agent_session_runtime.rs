// The live session and its services, and the four ways to replace them.
//
// `core/agent-session-runtime.ts` exists because replacing a session is a *teardown then a rebuild*, not a
// reset: the current session must be aborted, its `session_shutdown` handlers must run, the host's UI
// teardown must happen while the old extension context is still valid, and only then is the new runtime
// created. Four operations share that shape - `/new`, `/resume`, `/fork`, `/import` - and each differs only
// in how it computes the next session manager.
//
// ## The order, and why it is the order
//
// `teardownCurrent`, in exactly this sequence:
//
//   1. **`abort()` and await it.** An in-flight response is settled first, so the aborted turn - including
//      its tool results - is persisted to the *outgoing* session before it is replaced. Skipping this loses
//      the turn the user just interrupted, which is the bug this order exists to prevent.
//   2. **`session_shutdown` with the reason and target file.** An extension that flushes or saves state
//      hears it while its context is still attached.
//   3. **The host's `beforeSessionInvalidate` callback.** Synchronous on purpose: it detaches
//      extension-provided UI components, which must not yield to the event loop because the extension
//      context they hold is about to become stale.
//   4. **`dispose()`.**
//
// Then the new runtime is created and applied, and *then* the rebind and the caller's `withSession`
// callback run - after the replacement, so a caller that registers handlers sees the new session.
//
// ## Cancellable first
//
// `session_before_switch` and `session_before_fork` run **before** any teardown, and a `cancel` reply
// returns `{ cancelled: true }` with the current session untouched. That is why the checks come first in
// each method: an extension that asks "are you sure?" must be able to say no before anything is destroyed.
//
// ## Diagnostics, once
//
// Each replacement collects its own diagnostics, and a host calls `take_unreported_diagnostics` at startup
// and after each one. A diagnostic with the same type *and* message as one already returned is left out, so
// an unchanged settings warning is not repeated on every `/new`. That dedupe is keyed on the pair rather
// than on identity, because the messages are regenerated from scratch each time.
//
// ## Seams
//
// The session is [`crate::core::agent_session::AgentSession`] and the services are
// [`crate::core::agent_session_services::AgentSessionServices`]; both are ported. What is *not* is
// `core/session-manager.ts`'s constructors (`open`, `create`, `createBranchedSession`) and the extension
// runner's `emitSessionShutdownEvent`. Those arrive as the [`RuntimeSessionFactory`] and
// [`SessionTeardown`] members of [`RuntimeDependencies`], so this module keeps the lifecycle rules - which
// is all it is - and states precisely what it needs from the two.

use std::sync::{Arc, Mutex};

use crate::core::agent_session::AgentSession;
use crate::core::agent_session_services::{
    AgentSessionRuntimeDiagnostic, AgentSessionServices, DiagnosticLevel,
};
use crate::core::sdk::CreateAgentSessionResult;

/// `SessionImportFileNotFoundError`: `/import` was given a path that does not exist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionImportFileNotFoundError {
    /// The resolved path.
    pub file_path: String,
}

impl SessionImportFileNotFoundError {
    /// The message the original's constructor builds.
    #[must_use]
    pub fn message(&self) -> String {
        format!("File not found: {}", self.file_path)
    }
}

impl std::fmt::Display for SessionImportFileNotFoundError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for SessionImportFileNotFoundError {}

/// What a replacement can be refused with.
///
/// Typed rather than a `String` because the caller has to tell "an extension cancelled it" from "the file is
/// not there" from "the cwd is gone" - each gets a different message, and two of the three are not errors a
/// user should see as failures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeError {
    /// An extension's `session_before_switch`/`session_before_fork` cancelled it.
    Cancelled,
    /// `/import` was given a path that does not exist.
    ImportFileNotFound(SessionImportFileNotFoundError),
    /// The target entry does not exist, or is not a valid fork point.
    InvalidForkEntry(String),
    /// A persisted session has no file to fork or clone.
    PersistedSessionWithoutFile,
    /// The session was never saved, so there is nothing to clone.
    UnsavedSession,
    /// The branch could not be created.
    BranchCreationFailed,
    /// The imported session's cwd does not exist and no override was given.
    MissingCwd(String),
    /// The file system refused an operation.
    Io(String),
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RuntimeError::Cancelled => formatter.write_str("cancelled"),
            RuntimeError::ImportFileNotFound(error) => formatter.write_str(&error.message()),
            RuntimeError::InvalidForkEntry(message) => formatter.write_str(message),
            RuntimeError::PersistedSessionWithoutFile => {
                formatter.write_str("Persisted session is missing a session file")
            }
            RuntimeError::UnsavedSession => formatter.write_str(
                "This session has not been saved yet. Send a message before cloning or forking it.",
            ),
            RuntimeError::BranchCreationFailed => {
                formatter.write_str("Failed to create forked session")
            }
            RuntimeError::MissingCwd(message) => formatter.write_str(message),
            RuntimeError::Io(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for RuntimeError {}

/// `CreateAgentSessionRuntimeResult`: a created session, its services, and what went wrong building them.
pub struct CreateAgentSessionRuntimeResult {
    /// The session.
    pub result: CreateAgentSessionResult,
    /// The services it runs against.
    pub services: AgentSessionServices,
    /// Diagnostics collected while building it.
    pub diagnostics: Vec<AgentSessionRuntimeDiagnostic>,
}

impl std::fmt::Debug for CreateAgentSessionRuntimeResult {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CreateAgentSessionRuntimeResult")
            .field("diagnostics", &self.diagnostics.len())
            .field("cwd", &self.services.cwd)
            .finish_non_exhaustive()
    }
}

/// `SessionStartEvent`'s `reason`, for the events a replacement emits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartReason {
    /// `/new`.
    New,
    /// `/resume` and `/import`.
    Resume,
    /// `/fork`.
    Fork,
}

impl StartReason {
    /// The wire spelling, which is also the `session_shutdown` reason for the same operation.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            StartReason::New => "new",
            StartReason::Resume => "resume",
            StartReason::Fork => "fork",
        }
    }
}

/// The cwd and session a replacement starts from.
pub struct RuntimeTarget {
    /// The working directory the new services are bound to.
    pub cwd: String,
    /// The global config directory, carried over unchanged.
    pub agent_dir: String,
    /// The transcript store for the new session.
    pub session_manager: Arc<dyn crate::core::sdk::SessionTargets>,
    /// Why the new session started.
    pub reason: StartReason,
    /// The session file that was active before.
    pub previous_session_file: Option<String>,
}

impl std::fmt::Debug for RuntimeTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeTarget")
            .field("cwd", &self.cwd)
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

/// Where a fork starts from: `"before"` the entry's parent, or `"at"` the entry itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkPosition {
    /// The history before the entry, which is the default.
    Before,
    /// Up to and including the entry.
    At,
}

/// The session-manager operations a replacement needs, which `core/session-manager.ts` owns.
///
/// Five members, each of which constructs or rewrites a store. They are a trait because that module is
/// being ported beside this one; a store implementation supplies them and the lifecycle above does not
/// change. `open` and `create` take the same arguments the original's statics do.
pub trait SessionFactory: Send + Sync {
    /// `SessionManager.open(path, sessionDir?, cwdOverride?)`.
    fn open(
        &self,
        path: &str,
        session_dir: Option<&str>,
        cwd_override: Option<&str>,
    ) -> Result<Arc<dyn crate::core::sdk::SessionTargets>, String>;

    /// `SessionManager.create(cwd, sessionDir)`, followed by `newSession({ parentSession })` when a
    /// parent is given.
    ///
    /// The original does both in that order: it creates the manager and then resets its header with the
    /// parent, which writes the same `parentSession` field into the same new file that creating with the
    /// parent would. Passing it here is one constructor rather than two writes.
    fn create(
        &self,
        cwd: &str,
        session_dir: &str,
        parent_session: Option<&str>,
    ) -> Result<Arc<dyn crate::core::sdk::SessionTargets>, String>;

    /// `SessionManager.inMemory(cwd)`, followed by the same `newSession({ parentSession })` reset.
    ///
    /// Parentless when the session has no file to name, which is what the original passes for `/new`.
    fn in_memory(
        &self,
        cwd: &str,
        parent_session: Option<&str>,
    ) -> Arc<dyn crate::core::sdk::SessionTargets>;
}

/// The host's own lifecycle answers for a replacement, alongside the dispatch that goes through the
/// session's extension runtime.
///
/// The extension-side halves already run: [`AgentSessionRuntime::teardown_current`] dispatches
/// `session_shutdown` through the session's own runner, and `extension_before_switch`/
/// `extension_before_fork` ask the runner for a veto. What is left for the host is what the runner
/// cannot know - its own UI cleanup - and the two questions an embedding host may answer for itself:
/// "did your surface cancel?" and "run your shutdown work".
pub trait SessionTeardown: Send + Sync {
    /// Whether `session_before_switch` cancelled the replacement.
    fn before_switch(&self, reason: StartReason, target_session_file: Option<&str>) -> bool;

    /// Whether `session_before_fork` cancelled it.
    fn before_fork(&self, entry_id: &str, position: ForkPosition) -> bool;

    /// Runs `session_shutdown` handlers.
    ///
    /// Synchronous: the handler's own work is what the host waits for, and a caller that needs to spawn
    /// does so inside. The alternative would make teardown cancellable halfway through, which is worse.
    fn shutdown(&self, reason: StartReason, target_session_file: Option<&str>);
}

/// The two collaborators a replacement needs, plus the factory that builds the next runtime.
pub struct RuntimeDependencies {
    /// The session-manager constructors.
    pub sessions: Arc<dyn SessionFactory>,
    /// The extension runner's shutdown and cancellation dispatch.
    pub teardown: Arc<dyn SessionTeardown>,
    /// Builds the next runtime: services for the target, then a session from them.
    ///
    /// A function rather than a closure field so a caller can pass one that reads process-global inputs,
    /// which is what the original's factory does.
    pub create_runtime:
        Arc<dyn Fn(RuntimeTarget) -> futures_like::CreateRuntimeFuture + Send + Sync>,
}

impl std::fmt::Debug for RuntimeDependencies {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeDependencies")
            .finish_non_exhaustive()
    }
}

/// The future a [`RuntimeDependencies::create_runtime`] factory returns.
///
/// A boxed future because a `dyn Fn` returning `impl Future` is not object-safe, and the factory has to be
/// storable. The module is named for the reason: a boxed future is this module's one concession to
/// dynamic dispatch over an async closure.
pub mod futures_like {
    /// The boxed future a runtime factory answers.
    pub type CreateRuntimeFuture = std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<super::CreateAgentSessionRuntimeResult, String>>
                + Send,
        >,
    >;
}

/// The callback a host registers to re-attach its UI to a replaced session.
///
/// Named because it appears three times - the field, the setter and the local in `finish` - and an
/// `Arc<dyn Fn(&AgentSession) + Send + Sync>` written out three times is where a reader stops checking that
/// the three agree.
pub type SessionRebind = Arc<dyn Fn(&AgentSession) + Send + Sync>;

/// The host's synchronous teardown, run while the extension context is still valid.
pub type SessionInvalidateHook = Arc<dyn Fn() + Send + Sync>;

/// The live session and its services: `AgentSessionRuntime`.
pub struct AgentSessionRuntime {
    session: Mutex<AgentSession>,
    /// The store the session was built on, which carries the two members the session layer never asks:
    /// where a new session file goes, and whether this session is persisted at all.
    targets: Mutex<Arc<dyn crate::core::sdk::SessionTargets>>,
    services: Mutex<AgentSessionServices>,
    dependencies: Arc<RuntimeDependencies>,
    diagnostics: Mutex<Vec<AgentSessionRuntimeDiagnostic>>,
    model_fallback_message: Mutex<Option<String>>,
    /// `type\0message` of every diagnostic already returned, so a replacement does not repeat one.
    reported: Mutex<Vec<(DiagnosticLevel, String)>>,
    rebind_session: Mutex<Option<SessionRebind>>,
    before_session_invalidate: Mutex<Option<SessionInvalidateHook>>,
}

impl std::fmt::Debug for AgentSessionRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentSessionRuntime")
            .field("cwd", &self.cwd())
            .field(
                "diagnostics",
                &self.diagnostics.lock().expect("diagnostics lock").len(),
            )
            .finish_non_exhaustive()
    }
}

impl AgentSessionRuntime {
    /// A runtime for a session that already exists.
    #[must_use]
    pub fn new(
        session: AgentSession,
        targets: Arc<dyn crate::core::sdk::SessionTargets>,
        services: AgentSessionServices,
        dependencies: Arc<RuntimeDependencies>,
        diagnostics: Vec<AgentSessionRuntimeDiagnostic>,
        model_fallback_message: Option<String>,
    ) -> Self {
        Self {
            session: Mutex::new(session),
            targets: Mutex::new(targets),
            services: Mutex::new(services),
            dependencies,
            diagnostics: Mutex::new(diagnostics),
            model_fallback_message: Mutex::new(model_fallback_message),
            reported: Mutex::new(Vec::new()),
            rebind_session: Mutex::new(None),
            before_session_invalidate: Mutex::new(None),
        }
    }

    /// The services the current session runs against.
    #[must_use]
    pub fn with_services<T>(&self, read: impl FnOnce(&AgentSessionServices) -> T) -> T {
        read(&self.services.lock().expect("services lock"))
    }

    /// The store the current session runs on.
    #[must_use]
    pub fn targets(&self) -> Arc<dyn crate::core::sdk::SessionTargets> {
        Arc::clone(&self.targets.lock().expect("targets lock"))
    }

    /// The working directory, from the services.
    #[must_use]
    pub fn cwd(&self) -> String {
        self.services.lock().expect("services lock").cwd.clone()
    }

    /// The diagnostics the current runtime collected.
    #[must_use]
    pub fn diagnostics(&self) -> Vec<AgentSessionRuntimeDiagnostic> {
        self.diagnostics.lock().expect("diagnostics lock").clone()
    }

    /// Why the session started on a different model than it was saved with.
    #[must_use]
    pub fn model_fallback_message(&self) -> Option<String> {
        self.model_fallback_message
            .lock()
            .expect("model fallback lock")
            .clone()
    }

    /// `takeUnreportedDiagnostics`: the current runtime's diagnostics not returned yet, and marks them.
    ///
    /// The dedupe is on `(level, message)` rather than on the diagnostic itself, because each replacement
    /// rebuilds its list: an unchanged settings warning arrives as a new value with the same text, and it is
    /// that text the host must not print twice.
    pub fn take_unreported_diagnostics(&self) -> Vec<AgentSessionRuntimeDiagnostic> {
        let diagnostics = self.diagnostics.lock().expect("diagnostics lock").clone();
        let mut reported = self.reported.lock().expect("reported diagnostics lock");
        diagnostics
            .into_iter()
            .filter(|diagnostic| {
                let key = (diagnostic.level, diagnostic.message.clone());
                if reported.contains(&key) {
                    return false;
                }
                reported.push(key);
                true
            })
            .collect()
    }

    /// `setRebindSession`: a callback run after a replacement, with the new session.
    pub fn set_rebind_session(&self, rebind: Option<SessionRebind>) {
        *self.rebind_session.lock().expect("rebind lock") = rebind;
    }

    /// `setBeforeSessionInvalidate`: a callback run after `session_shutdown` and before disposal.
    pub fn set_before_session_invalidate(&self, callback: Option<SessionInvalidateHook>) {
        *self
            .before_session_invalidate
            .lock()
            .expect("invalidate callback lock") = callback;
    }

    /// The current session, for a host that needs to read it.
    ///
    /// The returned `Arc` is a snapshot of the handle: the runtime keeps its own copy so a replacement can
    /// swap it, and a caller holding this one keeps talking to the session it asked for.
    pub fn session(&self) -> AgentSession {
        AgentSession::from_core(self.session.lock().expect("session lock").core())
    }

    /// `teardownCurrent`, the four steps in the documented order.
    async fn teardown_current(
        &self,
        reason: StartReason,
        target_session_file: Option<&str>,
    ) -> Result<(), RuntimeError> {
        let session = self.session();
        // 1. Settle the in-flight response so the interrupted turn is persisted to the *outgoing* session.
        session.abort().await;
        // 2. The extensions hear it while their context is still attached. The session dispatches this
        // through the runner it owns; the host's teardown below is its own UI cleanup, which must not
        // depend on an extension having registered anything.
        session
            .dispatch_extension(crate::extensions::ExtensionEvent::SessionShutdown {
                by_extension: false,
            })
            .await;
        self.dependencies
            .teardown
            .shutdown(reason, target_session_file);
        // 3. The host's synchronous teardown, before the extension context becomes stale.
        if let Some(callback) = self
            .before_session_invalidate
            .lock()
            .expect("invalidate callback lock")
            .as_ref()
        {
            callback();
        }
        // 4.
        session.dispose();
        Ok(())
    }

    /// `emitBeforeSwitch`: an extension may cancel a replacement, before anything is torn down.
    ///
    /// The host's own veto is asked separately by the callers, so a host that has no extensions still
    /// answers the question its UI needs.
    async fn extension_before_switch(
        &self,
        reason: crate::extensions::SessionSwitchReason,
        target_session_file: Option<&str>,
    ) -> bool {
        self.extension_cancels(
            "session_before_switch",
            crate::extensions::ExtensionEvent::SessionBeforeSwitch {
                reason,
                target_session_file: target_session_file.map(str::to_owned),
            },
        )
        .await
    }

    /// `emitBeforeFork`: the same question for a fork.
    async fn extension_before_fork(&self, entry_id: &str) -> bool {
        self.extension_cancels(
            "session_before_fork",
            crate::extensions::ExtensionEvent::SessionBeforeFork {
                entry_id: Some(entry_id.to_owned()),
            },
        )
        .await
    }

    /// Dispatches a cancellable event and answers whether any handler asked to cancel.
    ///
    /// `has_handlers` first: the original skips the dispatch entirely when nothing listens, and a
    /// dispatch that ran anyway would report nothing but still cost a lock and a schedule.
    async fn extension_cancels(&self, tag: &str, event: crate::extensions::ExtensionEvent) -> bool {
        let session = self.session();
        let extensions = Arc::clone(session.extensions());
        if !extensions.has_handlers(tag) {
            return false;
        }
        let host = session.extension_host();
        match extensions.emit(&event, &host).await {
            Ok(replies) => replies
                .iter()
                .any(|reply| matches!(reply, crate::extensions::ExtensionReply::Cancel { .. })),
            Err(errors) => {
                for error in errors {
                    extensions.report_error(error);
                }
                false
            }
        }
    }

    /// `apply`: install the result of a replacement.
    fn apply(&self, result: CreateAgentSessionRuntimeResult) {
        *self.session.lock().expect("session lock") = result.result.session;
        *self.services.lock().expect("services lock") = result.services;
        *self.diagnostics.lock().expect("diagnostics lock") = result.diagnostics;
        *self
            .model_fallback_message
            .lock()
            .expect("model fallback lock") = result.result.model_fallback_message;
    }

    /// `finishSessionReplacement`: the rebind, then the caller's callback.
    async fn finish_session_replacement(&self) {
        if let Some(rebind) = self
            .rebind_session
            .lock()
            .expect("rebind lock")
            .as_ref()
            .map(Arc::clone)
        {
            let session = self.session();
            rebind(&session);
        }
    }

    /// `switchSession`: `/resume`. A path to a stored session, and an optional cwd override.
    ///
    /// The cwd check happens *before* teardown: [`crate::session_cwd::assert_session_cwd_exists`] refuses a
    /// session whose recorded cwd is gone, and tearing the current session down first would leave the user
    /// with nothing.
    pub async fn switch_session(
        &self,
        session_path: &str,
        cwd_override: Option<&str>,
    ) -> Result<SwitchOutcome, RuntimeError> {
        if self
            .extension_before_switch(
                crate::extensions::SessionSwitchReason::Resume,
                Some(session_path),
            )
            .await
            || self
                .dependencies
                .teardown
                .before_switch(StartReason::Resume, Some(session_path))
        {
            return Ok(SwitchOutcome::Cancelled);
        }
        let previous_session_file = self.session().session_file();
        let session_manager = self
            .dependencies
            .sessions
            .open(session_path, None, cwd_override)
            .map_err(RuntimeError::Io)?;
        self.assert_cwd(session_manager.as_ref())?;
        let next_file = session_manager.session_file().map(str::to_owned);
        self.teardown_current(StartReason::Resume, next_file.as_deref())
            .await?;
        let target = RuntimeTarget {
            cwd: session_manager.cwd().to_owned(),
            agent_dir: self
                .services
                .lock()
                .expect("services lock")
                .agent_dir
                .clone(),
            session_manager,
            reason: StartReason::Resume,
            previous_session_file,
        };
        self.run_target(target).await?;
        Ok(SwitchOutcome::Replaced)
    }

    /// `newSession`: `/new`, in the same directory (and in memory when the current session is).
    ///
    /// `parent_session` is the file the new session replaces, which the original writes into the new
    /// header: the RPC `new_session` command and an extension's `ctx.newSession()` pass it, while the
    /// interactive `/new` passes nothing.
    pub async fn new_session(
        &self,
        parent_session: Option<&str>,
    ) -> Result<SwitchOutcome, RuntimeError> {
        if self
            .extension_before_switch(crate::extensions::SessionSwitchReason::New, None)
            .await
            || self
                .dependencies
                .teardown
                .before_switch(StartReason::New, None)
        {
            return Ok(SwitchOutcome::Cancelled);
        }
        let session = self.session();
        let targets = self.targets();
        let previous_session_file = session.session_file();
        let session_dir = targets.session_dir();
        // A session that was never persisted stays in memory: writing a file for `/new` on an in-memory
        // session would create history the user never asked to keep.
        let session_manager = if targets.is_persisted() {
            self.dependencies
                .sessions
                .create(&self.cwd(), &session_dir, parent_session)
                .map_err(RuntimeError::Io)?
        } else {
            self.dependencies
                .sessions
                .in_memory(&self.cwd(), parent_session)
        };
        let next_file = session_manager.session_file().map(str::to_owned);
        self.teardown_current(StartReason::New, next_file.as_deref())
            .await?;
        let target = RuntimeTarget {
            cwd: self.cwd().to_owned(),
            agent_dir: self
                .services
                .lock()
                .expect("services lock")
                .agent_dir
                .clone(),
            session_manager,
            reason: StartReason::New,
            previous_session_file,
        };
        self.run_target(target).await?;
        Ok(SwitchOutcome::Replaced)
    }

    /// `fork`: a new session from an entry.
    ///
    /// `Before` requires the entry to be a **user message**: the fork starts at its parent and its text goes
    /// back to the editor, which is what "go back to before that prompt" means. `At` accepts any entry. A
    /// fork with no target (the root) starts a fresh session with the old file as its parent.
    pub async fn fork(
        &self,
        entry_id: &str,
        position: ForkPosition,
    ) -> Result<ForkOutcome, RuntimeError> {
        if self.extension_before_fork(entry_id).await
            || self.dependencies.teardown.before_fork(entry_id, position)
        {
            return Ok(ForkOutcome {
                cancelled: true,
                selected_text: None,
            });
        }
        let session = self.session();
        let targets = self.targets();
        let Some(selected_entry) = targets.store().entry(entry_id) else {
            return Err(RuntimeError::InvalidForkEntry(
                "Invalid entry ID for forking".to_owned(),
            ));
        };
        let mut selected_text = None;
        let target_leaf_id = match position {
            ForkPosition::At => Some(selected_entry.id().to_owned()),
            ForkPosition::Before => {
                if selected_entry.kind() != "message" {
                    return Err(RuntimeError::InvalidForkEntry(
                        "Invalid entry ID for forking".to_owned(),
                    ));
                }
                let text = user_text_of(&selected_entry).ok_or_else(|| {
                    RuntimeError::InvalidForkEntry("Invalid entry ID for forking".to_owned())
                })?;
                selected_text = Some(text);
                targets.store().parent_of(entry_id)
            }
        };
        let previous_session_file = session.session_file();
        if targets.is_persisted() {
            let current_session_file = session
                .session_file()
                .ok_or(RuntimeError::PersistedSessionWithoutFile)?;
            let session_dir = targets.session_dir();
            let Some(target_leaf_id) = target_leaf_id else {
                // A fork at the root: a new session whose parent is the old file. The original resets the
                // new manager's header with `newSession({ parentSession: currentSessionFile })`, which is
                // the same header field this constructor writes.
                let session_manager = self
                    .dependencies
                    .sessions
                    .create(&self.cwd(), &session_dir, Some(&current_session_file))
                    .map_err(RuntimeError::Io)?;
                session_manager
                    .store()
                    .append_model_change(&previous_session_file.clone().unwrap_or_default(), "");
                let next_file = session_manager.session_file().map(str::to_owned);
                self.teardown_current(StartReason::Fork, next_file.as_deref())
                    .await?;
                let target = RuntimeTarget {
                    cwd: self.cwd().to_owned(),
                    agent_dir: self
                        .services
                        .lock()
                        .expect("services lock")
                        .agent_dir
                        .clone(),
                    session_manager,
                    reason: StartReason::Fork,
                    previous_session_file,
                };
                self.run_target(target).await?;
                return Ok(ForkOutcome {
                    cancelled: false,
                    selected_text,
                });
            };
            if !std::path::Path::new(&current_session_file).exists() {
                return Err(RuntimeError::UnsavedSession);
            }
            let session_manager = self
                .dependencies
                .sessions
                .open(&current_session_file, Some(&session_dir), None)
                .map_err(RuntimeError::Io)?;
            // `createBranchedSession` is the store's own operation: the fork is a branch of the same file.
            session_manager.store().branch_to(&target_leaf_id);
            let next_file = session_manager.session_file().map(str::to_owned);
            self.teardown_current(StartReason::Fork, next_file.as_deref())
                .await?;
            let target = RuntimeTarget {
                cwd: session_manager.cwd().to_owned(),
                agent_dir: self
                    .services
                    .lock()
                    .expect("services lock")
                    .agent_dir
                    .clone(),
                session_manager,
                reason: StartReason::Fork,
                previous_session_file,
            };
            self.run_target(target).await?;
            return Ok(ForkOutcome {
                cancelled: false,
                selected_text,
            });
        }
        // In memory: the same store is branched, so there is no file to lose.
        self.teardown_current(StartReason::Fork, targets.session_file())
            .await?;
        match &target_leaf_id {
            Some(target_leaf_id) => targets.store().branch_to(target_leaf_id),
            None => targets.store().reset_leaf(),
        }
        let target = RuntimeTarget {
            cwd: self.cwd().to_owned(),
            agent_dir: self
                .services
                .lock()
                .expect("services lock")
                .agent_dir
                .clone(),
            session_manager: targets,
            reason: StartReason::Fork,
            previous_session_file,
        };
        self.run_target(target).await?;
        Ok(ForkOutcome {
            cancelled: false,
            selected_text,
        })
    }

    /// `importFromJsonl`: copy a `.jsonl` into the session directory and resume it.
    ///
    /// Two details that are rules rather than implementation: a source that is *already* the destination is
    /// not copied (importing a session in place must not fail on a copy onto itself), and a failing cwd check
    /// **removes the copy** so a retry with an override, or a fork, leaves no stray file.
    pub async fn import_from_jsonl(
        &self,
        input_path: &str,
        cwd_override: Option<&str>,
    ) -> Result<SwitchOutcome, RuntimeError> {
        let resolved = crate::utils::paths::resolve_path(
            input_path,
            "",
            &crate::utils::paths::PathInputOptions::default(),
        );
        if !std::path::Path::new(&resolved).exists() {
            return Err(RuntimeError::ImportFileNotFound(
                SessionImportFileNotFoundError {
                    file_path: resolved,
                },
            ));
        }
        let session_dir = self.targets().session_dir();
        if !std::path::Path::new(&session_dir).exists()
            && let Err(error) = std::fs::create_dir_all(&session_dir)
        {
            return Err(RuntimeError::Io(error.to_string()));
        }
        let file_name = resolved
            .rsplit('/')
            .next()
            .unwrap_or(resolved.as_str())
            .to_owned();
        let mut destination = format!("{session_dir}/{file_name}");
        let source_already_stored = destination == resolved;
        if !source_already_stored {
            // `<name>-<n>.<ext>`, so a second import of the same file does not overwrite the first.
            let (stem, extension) = split_extension(&destination);
            let mut suffix = 1;
            while std::path::Path::new(&destination).exists() {
                destination = format!("{session_dir}/{stem}-{suffix}{extension}");
                suffix += 1;
            }
        }
        if self
            .extension_before_switch(
                crate::extensions::SessionSwitchReason::Resume,
                Some(&destination),
            )
            .await
            || self
                .dependencies
                .teardown
                .before_switch(StartReason::Resume, Some(&destination))
        {
            return Ok(SwitchOutcome::Cancelled);
        }
        let previous_session_file = self.session().session_file();
        if !source_already_stored && let Err(error) = std::fs::copy(&resolved, &destination) {
            return Err(RuntimeError::Io(error.to_string()));
        }
        let session_manager = self
            .dependencies
            .sessions
            .open(&destination, Some(&session_dir), cwd_override)
            .map_err(RuntimeError::Io)?;
        if let Err(error) = self.assert_cwd(session_manager.as_ref()) {
            // The import did not happen: drop the copy so a retry leaves no stray file.
            if !source_already_stored {
                let _ = std::fs::remove_file(&destination);
            }
            return Err(error);
        }
        let next_file = session_manager.session_file().map(str::to_owned);
        self.teardown_current(StartReason::Resume, next_file.as_deref())
            .await?;
        let target = RuntimeTarget {
            cwd: session_manager.cwd().to_owned(),
            agent_dir: self
                .services
                .lock()
                .expect("services lock")
                .agent_dir
                .clone(),
            session_manager,
            reason: StartReason::Resume,
            previous_session_file,
        };
        self.run_target(target).await?;
        Ok(SwitchOutcome::Replaced)
    }

    /// `dispose`: the process-exit path.
    ///
    /// Also waits for credential writes in progress. An OAuth refresh may already have spent the old
    /// single-use refresh token, so exiting before the new one is saved would lose the login.
    pub async fn dispose(&self) {
        let session = self.session();
        session.abort().await;
        self.dependencies.teardown.shutdown(StartReason::New, None);
        if let Some(callback) = self
            .before_session_invalidate
            .lock()
            .expect("invalidate callback lock")
            .as_ref()
        {
            callback();
        }
        session.dispose();
        let runtime = Arc::clone(&self.services.lock().expect("services lock").model_runtime);
        let _ = runtime.settle_credential_writes().await;
    }

    /// Creates the next runtime, applies it, and finishes the replacement.
    async fn run_target(&self, target: RuntimeTarget) -> Result<(), RuntimeError> {
        *self.targets.lock().expect("targets lock") = Arc::clone(&target.session_manager);
        let result = (self.dependencies.create_runtime)(target)
            .await
            .map_err(RuntimeError::Io)?;
        self.apply(result);
        self.finish_session_replacement().await;
        Ok(())
    }

    /// `assertSessionCwdExists`, against the current runtime's cwd.
    fn assert_cwd(
        &self,
        session: &dyn crate::session_cwd::SessionCwdSource,
    ) -> Result<(), RuntimeError> {
        let issue = crate::session_cwd::get_missing_session_cwd_issue(session, &self.cwd());
        match issue {
            Some(issue) => Err(RuntimeError::MissingCwd(
                crate::session_cwd::format_missing_session_cwd_error(&issue),
            )),
            None => Ok(()),
        }
    }
}

/// `{ cancelled: false }` or `{ cancelled: true }`: the answer for a replacement that can be vetoed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchOutcome {
    /// The session was replaced.
    Replaced,
    /// An extension cancelled it; nothing changed.
    Cancelled,
}

impl SwitchOutcome {
    /// Whether it was cancelled, which is the member the original's object carries.
    #[must_use]
    pub fn cancelled(self) -> bool {
        matches!(self, SwitchOutcome::Cancelled)
    }
}

/// `{ cancelled, selectedText? }`: a fork's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkOutcome {
    /// Whether an extension cancelled it.
    pub cancelled: bool,
    /// The user message's text, for the editor, when the fork started before one.
    pub selected_text: Option<String>,
}

/// `extractUserMessageText`: a user message's text parts, joined.
///
/// A string body is returned as-is because that is what the original's `typeof content === "string"` branch
/// does; a block body contributes only its text blocks, so an image a user pasted does not become
/// "`[object Object]`" in the editor.
fn user_text_of(entry: &crate::core::agent_session::seams::SessionEntry) -> Option<String> {
    let crate::core::agent_session::seams::SessionEntry::Message { message, .. } = entry else {
        return None;
    };
    let dpi_agent::AgentMessage::Llm(dpi_ai_core::message::Message::User(user)) = message else {
        return None;
    };
    match &user.content {
        dpi_ai_core::message::UserContent::Blocks(blocks) => Some(
            blocks
                .iter()
                .filter_map(|block| match block {
                    dpi_ai_core::content::UserContentBlock::Text(text) => Some(text.text.clone()),
                    dpi_ai_core::content::UserContentBlock::Image(_) => None,
                })
                .collect::<Vec<_>>()
                .join(""),
        ),
        dpi_ai_core::message::UserContent::Text(text) => Some(text.clone()),
    }
}

/// Splits `path` into stem and extension for the import collision counter.
///
/// `parse(destinationPath)` in the original; the rule is that only the last `.` counts, so `a.b.jsonl`
/// becomes (`a.b`, `.jsonl`) and the counter's file keeps its full name.
fn split_extension(path: &str) -> (String, String) {
    let file_start = path.rfind('/').map(|index| index + 1).unwrap_or(0);
    match path[file_start..].rfind('.') {
        Some(index) => {
            let dot = file_start + index;
            (path[..dot].to_owned(), path[dot..].to_owned())
        }
        None => (path.to_owned(), String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_import_error_is_the_originals() {
        let error = SessionImportFileNotFoundError {
            file_path: "/tmp/x.jsonl".to_owned(),
        };
        assert_eq!(error.message(), "File not found: /tmp/x.jsonl");
    }

    /// The collision counter splits on the last dot, so a dotted stem keeps its dots.
    #[test]
    fn the_extension_split_takes_the_last_dot() {
        assert_eq!(
            split_extension("/s/a.b.jsonl"),
            ("/s/a.b".to_owned(), ".jsonl".to_owned())
        );
        assert_eq!(
            split_extension("/s/noext"),
            ("/s/noext".to_owned(), String::new())
        );
    }

    #[test]
    fn the_two_fork_refusals_read_as_the_original_writes_them() {
        assert_eq!(
            RuntimeError::InvalidForkEntry("Invalid entry ID for forking".to_owned()).to_string(),
            "Invalid entry ID for forking"
        );
        assert_eq!(
            RuntimeError::UnsavedSession.to_string(),
            "This session has not been saved yet. Send a message before cloning or forking it."
        );
    }
}
