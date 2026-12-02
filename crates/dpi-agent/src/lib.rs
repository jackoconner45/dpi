//! The agent loop, its event protocol, and the stateful `Agent`, ported from
//! `@earendil-works/pi-agent-core`.
//!
//! A run is one conversation turn at a time: an assistant response is streamed, its tool calls are
//! executed, the results are appended, and the loop decides whether to continue. Everything a
//! consumer renders - turn boundaries, deltas, tool execution, the final message list - is an
//! [`AgentEvent`] on one stream, in the order it happened.
//!
//! ```no_run
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! use std::sync::Arc;
//! use dpi_agent::{Agent, AgentContext, AgentMessage, HookSet, StreamFnSlot};
//! use dpi_ai_core::JsNumber;
//!
//! # let transport: Arc<dyn dpi_agent::StreamFn> = unimplemented!();
//! // A slot, not a global: the transport a run falls back to is the caller's to own.
//! let slot = StreamFnSlot::installed(transport);
//! let agent = Agent::new(dpi_agent::AgentOptions {
//!     stream_fn: slot.get().expect("just installed"),
//!     hooks: Arc::new(HookSet::default()),
//!     ..dpi_agent::AgentOptions::default()
//! });
//!
//! agent
//!     .prompt(AgentMessage::user_text("hello", JsNumber::new(0.0)))
//!     .await?;
//! assert!(!agent.state().messages.is_empty());
//! # Ok(()) }
//! ```
//!
//! # Two message types, and why
//!
//! [`AgentMessage`] is the transcript entry; [`dpi_ai_core::Message`] is what an LLM understands. Only
//! [`AgentHooks::convert_to_llm`] crosses between them, once per provider request, after
//! [`AgentHooks::transform_context`]. An app can therefore keep notifications, artifacts or status
//! lines in the transcript and filter them out of the request - which is the whole reason the
//! original keeps the two unions apart.
//!
//! # Concurrency and tool calls
//!
//! Tool calls from one assistant message run in **parallel** by default: each is prepared in source
//! order, then the prepared ones execute concurrently, each emitting `tool_execution_end` as it
//! finishes. The transcript still receives the tool results in *source* order, because a transcript
//! whose results are reordered no longer answers its own calls. `toolExecution: "sequential"`, or one
//! tool declaring `executionMode: "sequential"`, forces the whole batch to run one at a time. Both
//! orders are recorded by the oracle.
//!
//! # The stream function is a hook, not a global
//!
//! `stream-fn.ts` keeps one process-wide default. Here the fallback is a [`StreamFnSlot`] the caller
//! owns and can clone, so two agents in one process can install different transports. A caller that
//! wants one process-wide default puts a slot in its own `static`; the decision, and the global, then
//! belong to the application. See [`stream_fn`] for why it is a trait rather than an `Arc<dyn Fn>`.
//!
//! # Known deviations
//!
//! Each is a real difference from the original, stated at the place it occurs:
//!
//!   * **No detached task.** `agentLoop` starts the loop in a promise it never awaits and returns the
//!     stream. Rust has no detached task without a runtime, and `docs/PLAN.md` forbids the library
//!     from owning one, so the loop body is [`AgentRun::drive`] and the caller decides where it runs.
//!     Nothing about the event sequence changes.
//!   * **`CustomAgentMessages` is closed.** TypeScript grows `AgentMessage` by declaration merging;
//!     here a custom entry is [`CustomAgentMessage`] - a `role` plus a JSON payload - so the default
//!     conversion drops it instead of casting it to a `Message`. See [`message`].
//!   * **Hooks are traits, not fields.** `AgentLoopConfig` is one flat object with ten callbacks in
//!     the original; [`AgentHooks`] and [`ToolCallHooks`] are traits, with [`HookSet`] as the
//!     field-by-field form a caller that replaces one hook uses.
//!   * **The clock is an argument.** `Date.now()` and `performance.now()` are host state, so a run
//!     takes a [`Clock`]. The oracle uses [`clock::FrozenClock`], which is why a recorded timestamp is
//!     comparable at all.
//!   * **A stream that ends without a result is an error, not a hang.** The original awaits a promise
//!     nothing resolves; here the message is reported as failed with
//!     [`AgentError::StreamEndedWithoutResult`]. See [`agent_loop`].
//!   * **`getApiKey` is always awaited.** The original accepts a plain string too; a Rust hook is
//!     async, and a caller that has the key returns it from a ready future.
//!   * **`Agent::prompt` takes messages, not `string | message | message[]`.** Overloading on a union
//!     has no Rust analogue worth the confusion; [`AgentMessage::user_text`] and
//!     [`AgentMessage::user_with_images`] build the two shorthands the original offers.
//!   * **`streamProxy` needs an HTTP client.** Its request/response shape is ported; the fetch is a
//!     [`transport::HttpTransport`] the caller supplies, so this crate gains no HTTP dependency. See
//!     the module docs.

pub mod agent;
pub mod agent_loop;
pub mod cancel;
pub mod clock;
pub mod context;
pub mod error;
pub mod event;
pub mod hooks;
pub mod message;
pub mod proxy;
pub mod sink;
pub mod stream_fn;
pub mod tool;
pub mod tool_call;
pub mod tool_changes;
pub mod tool_hooks;
pub mod transport;

#[cfg(any(test, doctest))]
mod test_support;

pub use agent::{Agent, AgentInitialState, AgentOptions, AgentState};
pub use agent_loop::{
    AgentRun, agent_loop, agent_loop_continue, context_declarations, current_tools, frozen_clock,
    no_hooks, run_agent_loop, run_agent_loop_continue,
};
pub use cancel::CancelToken;
pub use clock::{Clock, FrozenClock, HostClock};
pub use context::AgentContext;
pub use error::AgentError;
pub use event::AgentEvent;
pub use hooks::{
    AgentHooks, AgentLoopConfig, AgentLoopTurnUpdate, AgentRequestUpdate, AgentTurnContext,
    DEFAULT_AGENT_IDENTITY, HookSet, NoHooks, PrepareRequestContext, QueueMode,
    ThinkingLevelUpdate, ToolCallHooks, TurnDecision, default_agent_identity,
};
pub use message::{AgentMessage, CustomAgentMessage, default_convert_to_llm};
pub use proxy::{ProxyStreamOptions, stream_proxy};
pub use sink::{EventFuture, EventSink};
pub use stream_fn::{StreamFn, StreamFnSlot, host_timing, stream_fn};
pub use tool::{
    AgentTool, AgentToolResult, ReplayPolicy, ToolExecution, ToolExecutionMode, ToolFailure,
    ToolFn, ToolInvocation, tool_fn, tool_reference,
};
pub use tool_call::{AgentToolCallOutcome, ExecutedToolCallBatch, run_tool_call};
pub use tool_changes::{declare_tool_changes, system_tool_change_message};
pub use tool_hooks::{
    AfterToolCallContext, AfterToolCallResult, BeforeToolCallContext, BeforeToolCallResult,
    ContentBlock,
};
