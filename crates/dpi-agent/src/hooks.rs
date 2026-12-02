// The caller's hooks: the transcript conversion, the request and turn hooks, and tool-call hooks.
//
// `AgentLoopConfig` in `types.ts` mixes data (`model`, the stream options, `toolExecution`) with
// seven optional callbacks and one required one. A struct of `Option<Arc<dyn Fn>>` would work but
// every signature would spell out a boxed future, so the callbacks are two traits instead:
//
//   * [`AgentHooks`] - the transcript-level hooks the loop itself calls: `convertToLlm` (required),
//     `transformContext`, `getApiKey`, `finishTurn`, `prepareRequest`, `prepareNextTurn`,
//     `getSteeringMessages`, `getFollowUpMessages`.
//   * [`ToolCallHooks`] - `beforeToolCall` and `afterToolCall`, which both the loop and
//     `runToolCall` call.
//
// Every method except `convert_to_llm` has a default that reproduces the original's "hook absent"
// behaviour, so an implementer writes only what it needs.
//
// [`HookSet`] is the field-by-field form: a struct of optional closures that implements both traits,
// which is what a caller who wants to replace one hook on a running [`crate::Agent`] mutates. The
// trait stays available for a caller that would rather have one type than a bag of fields.
//
// # Cancellation instead of `AbortSignal`
//
// The original passes an `AbortSignal` to every hook that can take one, and the hook is responsible
// for honouring it. The port passes [`CancelToken`], the same one-way flag a tool and a transport
// get, so a hook checks `signal.is_cancelled()`.
//
// `prepareNextTurn` is the exception in the original: the loop-level callback receives only the turn
// context, and `Agent` wraps it to add the signal. Here the signal is passed directly, which is what
// `Agent`'s wrapper achieved.

use std::sync::Arc;

use async_trait::async_trait;
use dpi_ai_core::{
    AssistantMessage, ClientIdentity, Message, Model, SimpleStreamOptions, ThinkingLevel,
    ToolResultMessage,
};
use serde::{Deserialize, Serialize};

use crate::cancel::CancelToken;
use crate::message::AgentMessage;
use crate::tool_hooks::{
    AfterToolCallContext, AfterToolCallResult, BeforeToolCallContext, BeforeToolCallResult,
};

/// The context the loop runs against: the transcript and the tools it can execute.
///
/// `tools` is what the runtime can execute; what the *model* may call is declared by the
/// transcript's system messages. [`crate::declare_tool_changes`] reconciles the two before each
/// request.
#[derive(Clone, Debug, Default)]
pub struct AgentContext {
    /// The transcript.
    pub messages: Vec<AgentMessage>,
    /// The executable tools.
    pub tools: Vec<Arc<dyn crate::tool::AgentTool>>,
}

impl AgentContext {
    /// A context with no messages and no tools.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The tool with `name`, if the runtime has one.
    #[must_use]
    pub fn tool(&self, name: &str) -> Option<&Arc<dyn crate::tool::AgentTool>> {
        self.tools.iter().find(|tool| tool.name() == name)
    }
}

/// The transcript state after a completed turn, handed to `finishTurn` and `prepareNextTurn`.
#[derive(Clone, Debug)]
pub struct AgentTurnContext {
    /// The assistant message that completed the turn.
    pub message: AssistantMessage,
    /// The tool results emitted for it, in assistant source order.
    pub tool_results: Vec<ToolResultMessage>,
    /// The context after the turn's messages were appended.
    pub context: AgentContext,
    /// The messages this run will return if it exits now.
    ///
    /// A prompt run includes the prompt messages; a continuation run does not include the
    /// pre-existing context.
    pub new_messages: Vec<AgentMessage>,
}

/// The decision `finishTurn` returns; `None` preserves normal scheduling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnDecision {
    /// Ensure at least one more provider request.
    Continue,
    /// End the run without polling queues or preparing another request.
    End,
}

/// A replacement for part of the run's state, applied before the next provider request.
#[derive(Clone, Debug, Default)]
pub struct AgentLoopTurnUpdate {
    /// Context for the next request.
    pub context: Option<AgentContext>,
    /// Messages to append before the next request, with the normal lifecycle events.
    pub messages: Vec<AgentMessage>,
    /// Model for the next request.
    pub model: Option<Model>,
    /// Thinking level for the next request.
    pub thinking_level: Option<ThinkingLevelUpdate>,
}

/// A `thinkingLevel` replacement, where `"off"` and a level are different values.
///
/// `AgentLoopTurnUpdate.thinkingLevel` is `ThinkingLevel | undefined` in the original, and
/// `"off"` clears `config.reasoning` rather than setting it. `Option<ThinkingLevelUpdate>` spells the
/// three states: absent keeps the current level, `Off` clears it, `Level` replaces it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThinkingLevelUpdate {
    /// Reasoning off, which is `undefined` in the request options.
    Off,
    /// A reasoning level.
    Level(ThinkingLevel),
}

impl ThinkingLevelUpdate {
    /// The request option this stands for: `Off` is `None`.
    #[must_use]
    pub fn to_option(self) -> Option<ThinkingLevel> {
        match self {
            Self::Off => None,
            Self::Level(level) => Some(level),
        }
    }
}

/// A replacement for the request being prepared: [`AgentLoopTurnUpdate`] without `messages`.
#[derive(Clone, Debug, Default)]
pub struct AgentRequestUpdate {
    /// Context for this request.
    pub context: Option<AgentContext>,
    /// Model for this request.
    pub model: Option<Model>,
    /// Thinking level for this request.
    pub thinking_level: Option<ThinkingLevelUpdate>,
}

/// The runtime state available immediately before a provider request.
#[derive(Clone, Debug)]
pub struct PrepareRequestContext {
    /// The context the request will be made with.
    pub context: AgentContext,
    /// The model the request will be made against.
    pub model: Model,
    /// The thinking level requested; `None` is `"off"`.
    pub thinking_level: Option<ThinkingLevel>,
}

/// The hooks the loop itself calls.
///
/// Every method except [`AgentHooks::convert_to_llm`] is optional, and its default reproduces the
/// original's behaviour when the hook is absent.
#[async_trait]
pub trait AgentHooks: Send + Sync {
    /// Converts the transcript into the messages the LLM understands.
    ///
    /// This is the only place `AgentMessage` becomes `Message`, and it is called once per turn. The
    /// original's contract is "must not throw or reject; return a safe fallback instead"; a Rust
    /// implementation that panics breaks the run the same way, so it is stated here too.
    ///
    /// The original allows a promise here; this is synchronous. A conversion that needs to await
    /// does its work in [`AgentHooks::transform_context`], which runs first and is async.
    fn convert_to_llm(&self, messages: &[AgentMessage]) -> Vec<Message>;

    /// Transforms the transcript before conversion, for pruning or external context injection.
    ///
    /// Default: the messages unchanged.
    async fn transform_context(
        &self,
        messages: Vec<AgentMessage>,
        _signal: &CancelToken,
    ) -> Vec<AgentMessage> {
        messages
    }

    /// Resolves an API key for the provider of this request, for short-lived OAuth tokens.
    ///
    /// Default: no key, so the request options' own `apiKey` applies.
    async fn get_api_key(&self, _provider: &str) -> Option<String> {
        None
    }

    /// Called after the turn's messages were emitted, immediately before `turn_end`.
    ///
    /// `Some(TurnDecision::End)` ends the run; `Continue` guarantees one more request, which a
    /// tool-result, steering or follow-up request already satisfies. Default: `None`, normal
    /// scheduling.
    async fn finish_turn(
        &self,
        _turn: &AgentTurnContext,
        _signal: &CancelToken,
    ) -> Option<TurnDecision> {
        None
    }

    /// Called immediately before every provider request, including the first.
    ///
    /// Pending messages have already been appended and emitted. The returned state replaces the
    /// run's for this and later requests. Default: no replacement.
    async fn prepare_request(
        &self,
        _request: &PrepareRequestContext,
        _signal: &CancelToken,
    ) -> Option<AgentRequestUpdate> {
        None
    }

    /// Called after `turn_end` when the loop will continue, immediately before the next turn starts.
    ///
    /// Default: no replacement. The signal is the original's `Agent`-level wrapper made explicit;
    /// the loop-level `prepareNextTurn` in `types.ts` receives no signal.
    async fn prepare_next_turn(
        &self,
        _turn: &AgentTurnContext,
        _signal: &CancelToken,
    ) -> Option<AgentLoopTurnUpdate> {
        None
    }

    /// Steering messages to inject after the current turn's tool calls.
    ///
    /// Default: none.
    async fn get_steering_messages(&self) -> Vec<AgentMessage> {
        Vec::new()
    }

    /// Follow-up messages to process after the agent would otherwise stop.
    ///
    /// Default: none.
    async fn get_follow_up_messages(&self) -> Vec<AgentMessage> {
        Vec::new()
    }
}

/// The hooks around one tool call, used by the loop and by [`crate::run_tool_call`].
#[async_trait]
pub trait ToolCallHooks: Send + Sync {
    /// Called after the arguments validate and before the tool runs.
    ///
    /// `Some(BeforeToolCallResult { block: true, .. })` prevents execution and produces an error
    /// tool result whose text is `reason`. Default: run the tool.
    async fn before_tool_call(
        &self,
        _context: &BeforeToolCallContext,
        _signal: &CancelToken,
    ) -> Option<BeforeToolCallResult> {
        None
    }

    /// Called after the tool runs, before `tool_execution_end` and the tool-result events.
    ///
    /// The returned override replaces the named parts of the result. Default: keep the result.
    async fn after_tool_call(
        &self,
        _context: &AfterToolCallContext,
        _signal: &CancelToken,
    ) -> Option<AfterToolCallResult> {
        None
    }
}

/// The hooks that do nothing: `HookSet::default()`'s behaviour, as a trait object.
pub struct NoHooks;

#[async_trait]
impl AgentHooks for NoHooks {
    fn convert_to_llm(&self, messages: &[AgentMessage]) -> Vec<Message> {
        crate::message::default_convert_to_llm(messages)
    }
}

#[async_trait]
impl ToolCallHooks for NoHooks {}

/// A boxed async closure, the shape every field of [`HookSet`] holds.
pub type AsyncHook<T> = Arc<dyn Fn(T) -> HookFuture + Send + Sync>;

/// The future an [`AsyncHook`] returns.
pub type HookFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// The hooks as a struct of optional closures, which is the original's shape.
///
/// Every field is optional and absent means the same as the trait default. This exists because the
/// original lets a caller replace one hook on a live [`crate::Agent`] (`agent.finishTurn = ...`),
/// which a single trait object cannot express without replacing all of them.
#[derive(Default)]
pub struct HookSet {
    /// Replaces [`AgentHooks::convert_to_llm`]; absent means the original's default filter.
    pub convert_to_llm: Option<ConvertToLlmFn>,
    /// Replaces [`AgentHooks::transform_context`].
    pub transform_context: Option<TransformContextFn>,
    /// Replaces [`AgentHooks::get_api_key`].
    pub get_api_key: Option<GetApiKeyFn>,
    /// Replaces [`AgentHooks::finish_turn`].
    pub finish_turn: Option<FinishTurnFn>,
    /// Replaces [`AgentHooks::prepare_request`].
    pub prepare_request: Option<PrepareRequestFn>,
    /// Replaces [`AgentHooks::prepare_next_turn`].
    pub prepare_next_turn: Option<PrepareNextTurnFn>,
    /// Replaces [`AgentHooks::get_steering_messages`].
    pub get_steering_messages: Option<MessagesFn>,
    /// Replaces [`AgentHooks::get_follow_up_messages`].
    pub get_follow_up_messages: Option<MessagesFn>,
    /// Replaces [`ToolCallHooks::before_tool_call`].
    pub before_tool_call: Option<BeforeToolCallFn>,
    /// Replaces [`ToolCallHooks::after_tool_call`].
    pub after_tool_call: Option<AfterToolCallFn>,
}

/// The future [`HookSet::transform_context`] returns.
pub type ContextFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Vec<AgentMessage>> + Send>>;
/// The future [`HookSet::get_api_key`] returns.
pub type ApiKeyFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>;
/// The future [`HookSet::finish_turn`] returns.
pub type FinishFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<TurnDecision>> + Send>>;
/// The future [`HookSet::prepare_request`] returns.
pub type RequestFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<AgentRequestUpdate>> + Send>>;
/// The future [`HookSet::prepare_next_turn`] returns.
pub type NextTurnFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<AgentLoopTurnUpdate>> + Send>>;
/// The future the message-queue hooks return.
pub type MessagesFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Vec<AgentMessage>> + Send>>;
/// The future [`HookSet::before_tool_call`] returns.
pub type BeforeFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<BeforeToolCallResult>> + Send>>;
/// The future [`HookSet::after_tool_call`] returns.
pub type AfterFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<AfterToolCallResult>> + Send>>;

// The replacement closures, one per hook the original lets a caller assign. Each is named because the
// field's type is two layers deep (`Arc` of a `dyn Fn` returning a boxed future) and a reader of the
// struct should see which hook a field replaces, not re-derive it from the signature.

/// The closure that replaces [`AgentHooks::convert_to_llm`].
pub type ConvertToLlmFn = Arc<dyn Fn(&[AgentMessage]) -> Vec<Message> + Send + Sync>;
/// The closure that replaces [`AgentHooks::transform_context`].
pub type TransformContextFn =
    Arc<dyn Fn(Vec<AgentMessage>, CancelToken) -> ContextFuture + Send + Sync>;
/// The closure that replaces [`AgentHooks::get_api_key`].
pub type GetApiKeyFn = Arc<dyn Fn(&str) -> ApiKeyFuture + Send + Sync>;
/// The closure that replaces [`AgentHooks::finish_turn`].
pub type FinishTurnFn = Arc<dyn Fn(AgentTurnContext, CancelToken) -> FinishFuture + Send + Sync>;
/// The closure that replaces [`AgentHooks::prepare_request`].
pub type PrepareRequestFn =
    Arc<dyn Fn(PrepareRequestContext, CancelToken) -> RequestFuture + Send + Sync>;
/// The closure that replaces [`AgentHooks::prepare_next_turn`].
pub type PrepareNextTurnFn =
    Arc<dyn Fn(AgentTurnContext, CancelToken) -> NextTurnFuture + Send + Sync>;
/// The closure that replaces one of the message-queue polls.
pub type MessagesFn = Arc<dyn Fn() -> MessagesFuture + Send + Sync>;
/// The closure that replaces [`ToolCallHooks::before_tool_call`].
pub type BeforeToolCallFn =
    Arc<dyn Fn(BeforeToolCallContext, CancelToken) -> BeforeFuture + Send + Sync>;
/// The closure that replaces [`ToolCallHooks::after_tool_call`].
pub type AfterToolCallFn =
    Arc<dyn Fn(AfterToolCallContext, CancelToken) -> AfterFuture + Send + Sync>;

#[async_trait]
impl AgentHooks for HookSet {
    fn convert_to_llm(&self, messages: &[AgentMessage]) -> Vec<Message> {
        match &self.convert_to_llm {
            Some(convert) => convert(messages),
            None => crate::message::default_convert_to_llm(messages),
        }
    }

    async fn transform_context(
        &self,
        messages: Vec<AgentMessage>,
        signal: &CancelToken,
    ) -> Vec<AgentMessage> {
        match &self.transform_context {
            Some(transform) => transform(messages, signal.clone()).await,
            None => messages,
        }
    }

    async fn get_api_key(&self, provider: &str) -> Option<String> {
        match &self.get_api_key {
            Some(get) => get(provider).await,
            None => None,
        }
    }

    async fn finish_turn(
        &self,
        turn: &AgentTurnContext,
        signal: &CancelToken,
    ) -> Option<TurnDecision> {
        match &self.finish_turn {
            Some(finish) => finish(turn.clone(), signal.clone()).await,
            None => None,
        }
    }

    async fn prepare_request(
        &self,
        request: &PrepareRequestContext,
        signal: &CancelToken,
    ) -> Option<AgentRequestUpdate> {
        match &self.prepare_request {
            Some(prepare) => prepare(request.clone(), signal.clone()).await,
            None => None,
        }
    }

    async fn prepare_next_turn(
        &self,
        turn: &AgentTurnContext,
        signal: &CancelToken,
    ) -> Option<AgentLoopTurnUpdate> {
        match &self.prepare_next_turn {
            Some(prepare) => prepare(turn.clone(), signal.clone()).await,
            None => None,
        }
    }

    async fn get_steering_messages(&self) -> Vec<AgentMessage> {
        match &self.get_steering_messages {
            Some(get) => get().await,
            None => Vec::new(),
        }
    }

    async fn get_follow_up_messages(&self) -> Vec<AgentMessage> {
        match &self.get_follow_up_messages {
            Some(get) => get().await,
            None => Vec::new(),
        }
    }
}

#[async_trait]
impl ToolCallHooks for HookSet {
    async fn before_tool_call(
        &self,
        context: &BeforeToolCallContext,
        signal: &CancelToken,
    ) -> Option<BeforeToolCallResult> {
        match &self.before_tool_call {
            Some(before) => before(context.clone(), signal.clone()).await,
            None => None,
        }
    }

    async fn after_tool_call(
        &self,
        context: &AfterToolCallContext,
        signal: &CancelToken,
    ) -> Option<AfterToolCallResult> {
        match &self.after_tool_call {
            Some(after) => after(context.clone(), signal.clone()).await,
            None => None,
        }
    }
}

impl std::fmt::Debug for HookSet {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HookSet")
            .field("convert_to_llm", &self.convert_to_llm.is_some())
            .field("transform_context", &self.transform_context.is_some())
            .field("get_api_key", &self.get_api_key.is_some())
            .field("finish_turn", &self.finish_turn.is_some())
            .field("prepare_request", &self.prepare_request.is_some())
            .field("prepare_next_turn", &self.prepare_next_turn.is_some())
            .field(
                "get_steering_messages",
                &self.get_steering_messages.is_some(),
            )
            .field(
                "get_follow_up_messages",
                &self.get_follow_up_messages.is_some(),
            )
            .field("before_tool_call", &self.before_tool_call.is_some())
            .field("after_tool_call", &self.after_tool_call.is_some())
            .finish()
    }
}

/// The request identity every run defaults to, `DEFAULT_AGENT_IDENTITY`.
///
/// dpi-ai's defaults with provider attribution to dpi. A caller's identity is merged over it field by
/// field, so `{ attribution: null }` sends no attribution headers.
#[must_use]
pub fn default_agent_identity() -> ClientIdentity {
    ClientIdentity {
        attribution: Some(Some(dpi_ai_core::dpi_attribution())),
        ..ClientIdentity::default()
    }
}

/// The original's `DEFAULT_AGENT_IDENTITY` spelling, for a caller porting code that names it.
///
/// A function rather than a `const` because `ClientIdentity` owns its strings; the original's constant
/// is shared by reference, and [`default_agent_identity`] is the same value without the
/// shared-mutation hazard. Spelled in the original's SCREAMING_CASE on purpose, as the ported constant
/// is what a caller searches for.
#[allow(non_snake_case)]
#[must_use]
pub fn DEFAULT_AGENT_IDENTITY() -> ClientIdentity {
    default_agent_identity()
}

/// A queue mode: how many queued messages one drain point injects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueueMode {
    /// Drain and inject every queued message at that point.
    All,
    /// Drain and inject only the oldest, leaving the rest for later drain points.
    #[default]
    OneAtATime,
}

/// The options a run's transport is called with, plus the run's own data members.
///
/// `AgentLoopConfig extends SimpleStreamOptions` in the original: one flat object holding both the
/// request options and the loop's own fields. Here the two are separate members - [`Self::options`]
/// is the request data, carried verbatim to the transport and to no one else - because mixing them
/// would put `convertToLlm` in a serde struct that must stay a faithful wire type.
#[derive(Clone)]
pub struct AgentLoopConfig {
    /// The model future requests are made against.
    pub model: Model,
    /// The caller's hooks.
    pub hooks: Arc<dyn AgentHooks>,
    /// The request options spread into every transport call.
    pub options: SimpleStreamOptions,
    /// The identity merged over [`default_agent_identity`], field by field.
    pub identity: Option<ClientIdentity>,
    /// How a multi-call assistant message's tool calls are executed.
    pub tool_execution: ToolExecutionMode,
    /// The tool-call hooks.
    pub tool_hooks: Arc<dyn ToolCallHooks>,
}

// `ToolExecutionMode` is declared next to the tool it describes.
use crate::tool::ToolExecutionMode;

impl AgentLoopConfig {
    /// A config with the given model and hooks, no request options and parallel tool execution.
    #[must_use]
    pub fn new(model: Model, hooks: Arc<dyn AgentHooks>) -> Self {
        Self {
            model,
            hooks,
            options: SimpleStreamOptions::default(),
            identity: None,
            tool_execution: ToolExecutionMode::Parallel,
            tool_hooks: Arc::new(NoHooks),
        }
    }

    /// The reasoning level the request asks for; `None` is `"off"`.
    #[must_use]
    pub fn thinking_level(&self) -> Option<ThinkingLevel> {
        self.options.reasoning
    }

    /// Applies a replacement's model and thinking level, keeping the rest.
    pub(crate) fn apply_update(
        &mut self,
        model: Option<Model>,
        thinking_level: Option<ThinkingLevelUpdate>,
    ) {
        if let Some(model) = model {
            self.model = model;
        }
        if let Some(thinking_level) = thinking_level {
            self.options.reasoning = thinking_level.to_option();
        }
    }
}

impl std::fmt::Debug for AgentLoopConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentLoopConfig")
            .field("model", &self.model.id)
            .field("options", &self.options)
            .field("identity", &self.identity)
            .field("tool_execution", &self.tool_execution)
            .finish_non_exhaustive()
    }
}
