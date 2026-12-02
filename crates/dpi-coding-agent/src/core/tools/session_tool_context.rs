// The context a built-in tool's `execute` reads in a live session.
//
// `core/extensions/runner.ts`'s `createToolContext`: the extension context plus `tools` and
// `executeTool()`. The original's session wraps *every* built-in definition through the extension
// runner - `_refreshToolRegistry` calls `wrapRegisteredTools([...this._baseToolDefinitions], runner)` -
// so `read` receives `ctx.model`, resizes an image with the selected model's own
// `inputLimits.images.resize`, and records `imageUnsupportedByModel` when that model takes no image.
// The crate's equivalent of that wrap is [`crate::core::tools::tool_definition_wrapper::ExecutableTool::with_context_factory`],
// and this module is the context it builds.
//
// ## Why a slot rather than a context per definition
//
// The definitions exist before the session does: the host builds them, puts them in
// `SessionDependencies::builtin_tools`, and only then calls `AgentSession::create`. The factory a
// definition carries therefore cannot hold the session yet. [`SessionToolContextSlot`] is the same
// answer `BuiltinActions` gives: a handle bound to the session once it exists, read when a call
// arrives. Its membership at call time is also why a model switch is visible without rebuilding a
// single tool.
//
// ## What `selected_model` answers
//
// [`crate::core::agent_session::SessionCore::limits_model`], the model the prompt path already uses
// for image limits. A routed (virtual) selection answers the physical model the next request goes to,
// which is the one whose profile applies.
//
// ## What is not here
//
// A nested call's `tool_execution_*` events are not dispatched: the crate's `ExtensionEvent` variants
// for them carry no `parentToolCallId`, so forwarding one would drop the marker that says the call was
// nested - a wrong event rather than a missing one. The nested call's `tool_call`/`tool_result` hooks
// *are* dispatched, because those are what permissions and result interception are made of.

use std::sync::{Arc, Mutex, Weak};

use dpi_agent::tool_call::run_tool_call;
use dpi_agent::{AgentTool, AgentToolResult, CancelToken};
use dpi_ai_core::{Extra, JsonObject, JsonValue};

use crate::core::agent_session::SessionCore;
use crate::core::nested_tool_calls::{
    NestedCallSummary, NestedToolCallHost, NestedToolCallOptions, NestedToolCallRunner,
    NestedToolExecutionEvent,
};
use crate::core::tools::tool_definition_wrapper::ToolContextFactory;
use crate::extensions::tool_definition::{
    AgentToolCallOutcome, ExecuteToolOptions, ExtensionToolContext, ToolModel,
};
use crate::extensions::{ExtensionHost, ExtensionMode};

/// The handle a session's tool definitions carry, bound once the session exists.
///
/// A `Weak` to the session because the session owns the tool definitions (through its registry), so a
/// strong handle here would keep the session alive from inside its own tool table.
pub struct SessionToolContextSlot {
    /// The working directory the definitions were built for, which an unbound context answers.
    cwd: String,
    /// The bound session, and the nested-call runner that runs against it.
    ///
    /// One lock for both: the runner is created with the session and is meaningless without it, so
    /// two slots could disagree about whether the session is bound.
    bound: Mutex<Option<Bound>>,
}

/// A bound session and the nested-call runner that runs against it.
struct Bound {
    session: Weak<SessionCore>,
    runner: Arc<NestedToolCallRunner>,
}

impl SessionToolContextSlot {
    /// A slot for definitions whose tools run in `cwd`, not yet bound.
    ///
    /// Shared from the start because [`Self::context_factory`] hands every definition a second
    /// handle to it: a bare `Self` would have to be wrapped by each caller before it could be used.
    #[must_use]
    pub fn new(cwd: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            cwd: cwd.into(),
            bound: Mutex::new(None),
        })
    }

    /// Points the slot at the session its tools run in.
    ///
    /// Called once, after `AgentSession::create`: the definitions need the slot to exist first, and
    /// the slot needs the session, and this is the ordering that breaks that cycle. A rebind (a fork
    /// installing a new core) replaces both the session and its runner.
    pub fn bind(&self, session: &Arc<SessionCore>) {
        let host = Arc::new(SessionNestedCallHost {
            session: Arc::downgrade(session),
        });
        *self
            .bound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Bound {
            session: Arc::downgrade(session),
            runner: Arc::new(NestedToolCallRunner::new(host)),
        });
    }

    /// The factory a tool definition carries, `wrapRegisteredTools`' second argument.
    ///
    /// The context is built per call, not per definition, so it reads the session as the call starts:
    /// a model switch between two calls is visible to the second.
    #[must_use]
    pub fn context_factory(self: &Arc<Self>) -> ToolContextFactory {
        let slot = Arc::clone(self);
        Arc::new(move |tool_call_id, signal| slot.context(tool_call_id, signal))
    }

    /// The context for one call, bound or not.
    fn context(
        self: &Arc<Self>,
        tool_call_id: &str,
        signal: Option<&CancelToken>,
    ) -> Arc<dyn ExtensionToolContext> {
        let bound = self
            .bound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(bound) = bound.as_ref()
            && let Some(session) = bound.session.upgrade()
        {
            let store = session.store();
            return Arc::new(SessionToolContext {
                model: session
                    .limits_model()
                    .map(|model| ToolModel::from_model(&model)),
                selection: session
                    .model()
                    .map(|model| (model.provider.as_str().to_owned(), model.id.clone())),
                session_id: store.session_id(),
                session_file: store.session_file(),
                thinking_level: dpi_ai::models::thinking_level_name(session.thinking_level())
                    .to_owned(),
                session,
                tool_call_id: tool_call_id.to_owned(),
                runner: Arc::clone(&bound.runner),
                default_signal: signal.cloned(),
            });
        }
        Arc::new(UnboundToolContext {
            cwd: self.cwd.clone(),
            tool_call_id: tool_call_id.to_owned(),
        })
    }

    /// The record of the nested calls a model-issued call made, `takeRecord`.
    ///
    /// `None` when nothing is bound or the call made no nested call. The original reads this when the
    /// model-issued call finishes and attaches it to that call's result message; the session's
    /// tool-result path does not do that yet, so the record is discarded when the call's context is
    /// dropped and this answers only while the call is still running.
    #[must_use]
    pub fn take_record(&self, tool_call_id: &str) -> Option<NestedCallSummary> {
        let bound = self
            .bound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        bound
            .as_ref()
            .and_then(|bound| bound.runner.take_record(tool_call_id))
    }

    /// Whether a live session is behind the slot.
    fn is_bound(&self) -> bool {
        self.bound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|bound| bound.session.strong_count() > 0)
    }
}

impl std::fmt::Debug for SessionToolContextSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionToolContextSlot")
            .field("cwd", &self.cwd)
            .field("bound", &self.is_bound())
            .finish()
    }
}

/// The extension context a built-in tool's `execute` is handed in a session.
pub struct SessionToolContext {
    /// The session the call runs in.
    session: Arc<SessionCore>,
    /// The call this context was built for, which nested calls are numbered under.
    tool_call_id: String,
    /// The model facts, read once when the call started.
    ///
    /// `selected_model` answers a reference, so the facts cannot be borrowed from the session's live
    /// selection; the original reads `ctx.model` at the same instant - the call's start - so the
    /// snapshot is the same value.
    model: Option<ToolModel>,
    /// The selected model as a spawned command exports it, `(provider, model id)`.
    ///
    /// The selection, not [`SessionToolContext::model`]'s limits model: a virtual model routes image
    /// limits to its physical target, while `DPI_PROVIDER`/`DPI_MODEL` name what the user chose.
    selection: Option<(String, String)>,
    /// The session id a spawned command sees, `ctx.sessionManager.getSessionId()`.
    session_id: String,
    /// The session file a spawned command sees, when the session is persisted.
    session_file: Option<String>,
    /// The thinking level a spawned command sees, as its wire spelling.
    thinking_level: String,
    /// Runs the nested calls this context issues.
    runner: Arc<NestedToolCallRunner>,
    /// The calling tool's signal, which a nested call inherits unless it supplies its own.
    default_signal: Option<CancelToken>,
}

impl ExtensionHost for SessionToolContext {
    fn mode(&self) -> ExtensionMode {
        self.session.extension_mode()
    }

    fn cwd(&self) -> &str {
        &self.session.dependencies().cwd
    }

    fn is_idle(&self) -> bool {
        self.session.is_idle()
    }

    fn is_project_trusted(&self) -> bool {
        self.session.settings().is_project_trusted()
    }

    fn model(&self) -> Option<(&str, &str)> {
        self.selection
            .as_ref()
            .map(|(provider, model)| (provider.as_str(), model.as_str()))
    }

    fn session_id(&self) -> Option<&str> {
        Some(&self.session_id)
    }

    fn session_file(&self) -> Option<&str> {
        self.session_file.as_deref()
    }

    fn thinking_level(&self) -> Option<&str> {
        // The original exports `ctx.thinkingLevel` whenever it is set, and `off` is a value there,
        // not an absence.
        Some(&self.thinking_level)
    }
}

#[async_trait::async_trait]
impl ExtensionToolContext for SessionToolContext {
    fn tools(&self) -> Vec<Arc<dyn AgentTool>> {
        // `ctx.tools` is `_getCallableTools()`: the tools a nested call may reach, not the declared
        // ones. A codemode script iterates this list to decide what it can call.
        self.session.callable_tools()
    }

    fn selected_model(&self) -> Option<&ToolModel> {
        self.model.as_ref()
    }

    async fn execute_tool(
        &self,
        name: &str,
        arguments: JsonValue,
        options: ExecuteToolOptions,
    ) -> AgentToolCallOutcome {
        let signal = options
            .signal
            .clone()
            .or_else(|| self.default_signal.clone());
        let arguments = match arguments {
            JsonValue::Object(arguments) => arguments,
            // `executeTool(name, args)` takes an arguments *object*; a caller that hands this trait
            // something else came through a host bridge, which is the trust boundary that allowed it.
            // `runToolCall` would reject it at validation; the runner takes the object, so a scalar
            // becomes an empty one and the schema reports the missing member by name.
            _ => JsonObject::new(),
        };
        let clock = Arc::clone(&self.session.dependencies().clock);
        let outcome = self
            .runner
            .execute(
                &self.tool_call_id,
                name,
                arguments,
                NestedToolCallOptions {
                    signal: signal.clone(),
                    on_update: options.on_update,
                },
                move || clock.now_monotonic_ms(),
            )
            .await;
        AgentToolCallOutcome {
            result: error_flagged(outcome.result, outcome.is_error),
            tool_call_id: outcome.tool_call.id,
        }
    }
}

impl Drop for SessionToolContext {
    fn drop(&mut self) {
        // The runner keeps one scope per calling call so its nested calls share a record and a
        // counter. The host that would read the record (the model-issued call's result message) does
        // not exist yet, so the scope is released here; without this, every call that made a nested
        // call would leave one behind for the life of the session.
        let _ = self.runner.take_record(&self.tool_call_id);
    }
}

/// The context a definition's factory builds when no session is bound.
///
/// The original has no such context: a tool outside a session gets `ctx === undefined` and reads the
/// same defaults. Answering that as a context keeps `ToolInvocation::context` from being a second,
/// unexercised shape: `selected_model` is `None` (the fallback resize profile, no
/// `imageUnsupportedByModel`), `tools` is empty, and `execute_tool` refuses with the runner's own
/// message for a context that cannot run one.
pub struct UnboundToolContext {
    /// The definitions' working directory.
    cwd: String,
    /// The call the context was created for, so a refusal names its id.
    tool_call_id: String,
}

impl ExtensionHost for UnboundToolContext {
    fn mode(&self) -> ExtensionMode {
        // Nothing can draw in a context with no session; the headless mode is the honest answer.
        ExtensionMode::Print
    }

    fn cwd(&self) -> &str {
        &self.cwd
    }

    fn is_idle(&self) -> bool {
        true
    }

    fn is_project_trusted(&self) -> bool {
        false
    }
}

#[async_trait::async_trait]
impl ExtensionToolContext for UnboundToolContext {
    fn tools(&self) -> Vec<Arc<dyn AgentTool>> {
        Vec::new()
    }

    async fn execute_tool(
        &self,
        _name: &str,
        _arguments: JsonValue,
        _options: ExecuteToolOptions,
    ) -> AgentToolCallOutcome {
        // The original's answer when the runner has no `executeToolFn`: `Nested tool calls are not
        // available in this context`.
        AgentToolCallOutcome {
            result: error_result("Nested tool calls are not available in this context"),
            tool_call_id: format!("{}/0", self.tool_call_id),
        }
    }
}

/// The nested-call runner's view of the session, `NestedToolCallHost`.
struct SessionNestedCallHost {
    /// A `Weak` for the same reason the slot is: the session owns the runner.
    session: Weak<SessionCore>,
}

#[async_trait::async_trait]
impl NestedToolCallHost for SessionNestedCallHost {
    fn tools(&self) -> Vec<Arc<dyn AgentTool>> {
        self.session
            .upgrade()
            .map(|session| session.callable_tools())
            .unwrap_or_default()
    }

    fn is_sequential(&self) -> bool {
        // `Agent`'s execution mode is not on the session's surface, so a run configured sequential
        // reads as parallel here. The nested call still runs inline inside the calling tool, so the
        // only thing lost is waiting behind an unrelated sequential sibling.
        false
    }

    async fn run_tool_call(
        &self,
        tool_call_id: &str,
        name: &str,
        arguments: JsonObject,
        parent_tool_call_id: &str,
        signal: Option<CancelToken>,
        on_update: Option<Arc<dyn Fn(AgentToolResult) + Send + Sync>>,
    ) -> dpi_agent::AgentToolCallOutcome {
        let Some(session) = self.session.upgrade() else {
            return dpi_agent::AgentToolCallOutcome {
                tool_call: tool_call(tool_call_id, name, arguments),
                result: error_result("The session is no longer available"),
                is_error: true,
                duration_ms: None,
            };
        };
        let messages = session.agent().messages();
        let Some(assistant) = messages
            .iter()
            .rev()
            .find_map(dpi_agent::AgentMessage::as_assistant)
            .cloned()
        else {
            // `_findLastAssistantMessage` answered nothing: the call has no message to be attributed
            // to, so it is refused rather than run without one.
            return dpi_agent::AgentToolCallOutcome {
                tool_call: tool_call(tool_call_id, name, arguments),
                result: assistant_less_result(),
                is_error: true,
                duration_ms: None,
            };
        };
        let context = dpi_agent::AgentContext {
            messages,
            // `context.tools` is what the runtime can execute; the *callable* list below is what this
            // call resolves against, which is the original's split between `agent.state.tools` and
            // `_getCallableTools()`.
            tools: session.agent().tools(),
        };
        let hooks = ParentToolHooks {
            session: Arc::clone(&session),
            parent_tool_call_id: parent_tool_call_id.to_owned(),
        };
        let tools = session.callable_tools();
        let clock = Arc::clone(&session.dependencies().clock);
        let signal = signal.unwrap_or_default();
        let call = tool_call(tool_call_id, name, arguments);
        run_tool_call(
            call,
            &tools,
            &assistant,
            &context,
            &hooks,
            &signal,
            clock.as_ref(),
            on_update,
        )
        .await
    }

    async fn emit(&self, _event: NestedToolExecutionEvent) {
        // See the module note: the crate's `tool_execution_*` extension events cannot carry
        // `parentToolCallId`, so forwarding a nested one would describe it as a top-level call.
    }
}

/// The session's tool-call hooks, dispatching `tool_call` and `tool_result` for a nested call.
///
/// The same `SessionCore::before_tool_call`/`after_tool_call` a model-issued call runs through, which
/// is what makes a permission extension see nested calls too.
struct ParentToolHooks {
    session: Arc<SessionCore>,
    /// The call that issued the nested one, which both hooks report.
    parent_tool_call_id: String,
}

#[async_trait::async_trait]
impl dpi_agent::ToolCallHooks for ParentToolHooks {
    async fn before_tool_call(
        &self,
        context: &dpi_agent::tool_hooks::BeforeToolCallContext,
        _signal: &CancelToken,
    ) -> Option<dpi_agent::tool_hooks::BeforeToolCallResult> {
        self.session
            .before_tool_call(context, Some(&self.parent_tool_call_id))
            .await
    }

    async fn after_tool_call(
        &self,
        context: &dpi_agent::tool_hooks::AfterToolCallContext,
        _signal: &CancelToken,
    ) -> Option<dpi_agent::tool_hooks::AfterToolCallResult> {
        self.session
            .after_tool_call(context, Some(&self.parent_tool_call_id))
            .await
    }
}

/// A tool call the runtime will prepare, `ToolCall`.
fn tool_call(tool_call_id: &str, name: &str, arguments: JsonObject) -> dpi_ai_core::ToolCall {
    dpi_ai_core::ToolCall {
        kind: dpi_ai_core::content::ToolCallKind::ToolCall,
        id: tool_call_id.to_owned(),
        name: name.to_owned(),
        arguments,
        thought_signature: None,
        namespace: None,
        arguments_error: None,
        extra: Extra::new(),
    }
}

/// An error result whose text is the message, the shape every failure here takes.
fn error_result(message: &str) -> AgentToolResult {
    AgentToolResult {
        is_error: Some(true),
        ..AgentToolResult::text(message)
    }
}

/// The result for a call with no assistant message of its own, `{ content, details: {} }`.
///
/// The empty `details` is the original's: its refusal states a details object rather than leaving it
/// absent, and a caller reading `details.imageUnsupportedByModel` must see "no" rather than "unknown".
fn assistant_less_result() -> AgentToolResult {
    let mut result = error_result("No assistant message issued this call");
    result.details = Some(JsonValue::Object(JsonObject::new()));
    result
}

/// Folds the runtime's `isError` into the result, which is what a nested caller reads.
///
/// `AgentToolCallOutcome` here carries only the result, so an error the hooks or the tool reported
/// separately would otherwise be invisible to the caller.
fn error_flagged(mut result: AgentToolResult, is_error: bool) -> AgentToolResult {
    if is_error {
        result.is_error = Some(true);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_unbound_context_answers_no_model_and_refuses_a_nested_call() {
        let slot = SessionToolContextSlot::new("/work");
        let context = slot.context("call-1", None);
        assert_eq!(context.cwd(), "/work");
        assert!(context.selected_model().is_none());
        assert!(context.tools().is_empty());
        let outcome = context
            .execute_tool(
                "read",
                JsonValue::parse(r#"{"path":"a.txt"}"#).expect("json"),
                ExecuteToolOptions::default(),
            )
            .await;
        assert_eq!(
            outcome.result.text_content(),
            "Nested tool calls are not available in this context"
        );
        assert_eq!(outcome.result.is_error, Some(true));
        assert_eq!(outcome.tool_call_id, "call-1/0");
    }

    #[test]
    fn an_unbound_slot_reports_itself_unbound() {
        let slot = SessionToolContextSlot::new("/work");
        assert!(!slot.is_bound());
        assert!(slot.take_record("call-1").is_none());
    }
}
