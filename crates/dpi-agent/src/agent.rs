// The stateful `Agent`: transcript, queues, listeners, and the in-flight run.
//
// `Agent` is the wrapper an application talks to. It owns the transcript, the tool set, the model and
// the thinking level; it decides whether a run is in flight; it owns the steering and follow-up
// queues; and it reduces each loop event into its own state before handing the event to its listeners.
//
// # State, and the copy-on-assign rule
//
// `agent.ts` exposes `state` as an object with getter/setter pairs, so assigning `state.tools` copies
// the array. Rust has no property setters, so the same rules are methods: [`Agent::set_tools`] and
// [`Agent::set_messages`] take the vector by value (which is the copy), and the scalar fields are
// replaced through [`Agent::set_model`] and [`Agent::set_thinking_level`]. A caller cannot reach the
// fields, so the rule cannot be bypassed.
//
// # The in-flight run
//
// The original keeps `activeRun` with an `AbortController` and a promise; `waitForIdle()` returns that
// promise. Here a run is an `async fn` the agent awaits, guarded by a flag so a second entry point is
// refused synchronously, and cancellable through a [`CancelToken`] the agent holds while the run is
// active. [`Agent::abort`] from another task therefore stops the run at its next check, which is what
// aborting the `AbortController` achieved.
//
// The run's events do not go through an [`crate::EventSink`] held across an await with a borrowed
// closure; the agent calls [`crate::run_agent_loop`] with a sink that borrows `&self`, so
// [`Agent::process_event`] reduces the event and awaits the listeners on the same task and in the
// original's order.
//
// # Listeners
//
// A listener is awaited, in subscription order, after the state is reduced - which is what makes a slow
// subscriber part of a run's settlement, and why `agent_end` reaching a listener is not the same as the
// agent becoming idle. A listener can abort the run and steer, which is how a UI's stop button and its
// type-ahead reach the loop.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_ai_core::{
    AssistantMessage, ClientIdentity, JsNumber, Message, Model, ModelCost, ModelThinkingLevel,
    SimpleStreamOptions, ThinkingBudgets, ThinkingLevel, Transport, get_current_system_message,
    get_current_system_prompt, to_tool_declaration,
};

use crate::agent_loop::{run_agent_loop, run_agent_loop_continue};
use crate::cancel::CancelToken;
use crate::clock::{Clock, HostClock};
use crate::error::AgentError;
use crate::event::AgentEvent;
use crate::hooks::{
    AgentContext, AgentHooks, AgentLoopConfig, AgentLoopTurnUpdate, AgentRequestUpdate,
    AgentTurnContext, HookSet, PrepareRequestContext, QueueMode, ToolCallHooks, TurnDecision,
};
use crate::message::AgentMessage;
use crate::sink::EventSink;
use crate::stream_fn::StreamFn;
use crate::tool::{AgentTool, ToolExecutionMode};

/// The state `Agent` exposes: the transcript, the tools, and the run's live status.
#[derive(Clone, Debug)]
pub struct AgentState {
    /// The replayed system prompt, derived from the transcript's system messages.
    ///
    /// Read-only: to change it, append a system message with `content` or `sections`.
    pub system_prompt: String,
    /// The model future turns are made against.
    pub model: Model,
    /// The reasoning level future turns ask for; `None` is `"off"`.
    pub thinking_level: Option<ThinkingLevel>,
    /// The executable tools.
    pub tools: Vec<Arc<dyn AgentTool>>,
    /// The transcript.
    pub messages: Vec<AgentMessage>,
    /// Whether a run is in flight.
    ///
    /// Stays true until the awaited `agent_end` listeners settle, which is the original's rule.
    pub is_streaming: bool,
    /// The partial assistant message of the current response, if one is streaming.
    pub streaming_message: Option<AgentMessage>,
    /// The tool call ids currently executing.
    pub pending_tool_calls: Vec<String>,
    /// The error of the most recent failed or aborted turn, if any.
    pub error_message: Option<String>,
}

/// The members that seed an agent's state, `AgentInitialState`.
#[derive(Clone, Debug, Default)]
pub struct AgentInitialState {
    /// Seeds the leading system message, and the replayed prompt afterwards.
    pub system_prompt: Option<String>,
    /// The model for the first turn.
    pub model: Option<Model>,
    /// The reasoning level for the first turn.
    pub thinking_level: Option<ThinkingLevel>,
    /// The executable tools.
    pub tools: Vec<Arc<dyn AgentTool>>,
    /// An existing transcript.
    ///
    /// A leading system message in it wins over `system_prompt` and `tools`: the initial message is
    /// prepended only when the transcript does not start with one.
    pub messages: Vec<AgentMessage>,
}

/// The options [`Agent::new`] takes, `AgentOptions`.
#[derive(Clone)]
pub struct AgentOptions {
    /// Seeds the agent's state.
    pub initial_state: AgentInitialState,
    /// The transport every run is made with.
    pub stream_fn: Arc<dyn StreamFn>,
    /// The transcript conversion and the loop hooks.
    pub hooks: Arc<dyn AgentHooks>,
    /// The tool-call hooks.
    pub tool_hooks: Arc<dyn ToolCallHooks>,
    /// The request options spread into every transport call.
    pub options: SimpleStreamOptions,
    /// The identity merged over [`crate::default_agent_identity`], field by field.
    pub identity: Option<ClientIdentity>,
    /// How a multi-call assistant message's tool calls run.
    pub tool_execution: ToolExecutionMode,
    /// How many queued steering messages one drain point injects.
    pub steering_mode: QueueMode,
    /// How many queued follow-up messages one drain point injects.
    pub follow_up_mode: QueueMode,
    /// A session id forwarded to providers with cache-aware backends.
    pub session_id: Option<String>,
    /// Per-level thinking budgets forwarded to the transport.
    pub thinking_budgets: Option<ThinkingBudgets>,
    /// The preferred transport.
    pub transport: Transport,
    /// Cap on a provider-requested retry delay.
    pub max_retry_delay_ms: Option<JsNumber>,
    /// The clock every run reads.
    pub clock: Arc<dyn Clock>,
}

impl Default for AgentOptions {
    /// The original's defaults, except the transport: a caller must supply one, so the default is a
    /// transport whose every response is a failure naming that mistake. Receiving it as an `error`
    /// message beats a panic inside the loop.
    fn default() -> Self {
        Self {
            initial_state: AgentInitialState::default(),
            stream_fn: Arc::new(MissingStreamFn),
            hooks: Arc::new(HookSet::default()),
            tool_hooks: Arc::new(HookSet::default()),
            options: SimpleStreamOptions::default(),
            identity: None,
            tool_execution: ToolExecutionMode::Parallel,
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::OneAtATime,
            session_id: None,
            thinking_budgets: None,
            transport: Transport::Auto,
            max_retry_delay_ms: None,
            clock: Arc::new(HostClock),
        }
    }
}

/// A transport that answers every request with a failed response naming the missing configuration.
struct MissingStreamFn;

#[async_trait]
impl StreamFn for MissingStreamFn {
    async fn stream(
        &self,
        model: &Model,
        _context: dpi_ai_core::TranscriptContext,
        _options: SimpleStreamOptions,
    ) -> dpi_ai_core::AssistantMessageEventStream {
        let (sender, stream) =
            dpi_ai_core::AssistantMessageEventStream::new(dpi_ai_core::StreamTiming::host());
        let mut message = AssistantMessage::pending(
            model.api.clone(),
            model.provider.clone(),
            model.id.clone(),
            JsNumber::new(0.0),
        );
        message.stop_reason = dpi_ai_core::StopReason::Error;
        message.error_message = Some(AgentError::NoDefaultStreamFn.to_string());
        sender.end(Some(message));
        stream
    }
}

/// The model an agent starts with when its initial state names none, `DEFAULT_MODEL`.
///
/// The original's placeholder is deliberately unusable - `api: "unknown"`, an empty base URL, a zero
/// context window - so a run that reaches a provider unconfigured fails visibly.
#[must_use]
pub fn default_model() -> Model {
    Model {
        model_type: None,
        id: "unknown".to_string(),
        name: "unknown".to_string(),
        api: dpi_ai_core::Api::from("unknown"),
        provider: dpi_ai_core::ProviderId::from("unknown"),
        base_url: String::new(),
        input: Vec::new(),
        input_limits: None,
        cost: ModelCost::default(),
        headers: None,
        reasoning: false,
        thinking_level_map: None,
        prompt_cache: None,
        context_window: JsNumber::new(0.0),
        max_tokens: JsNumber::new(0.0),
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        compat: None,
        extra: dpi_ai_core::Extra::new(),
    }
}

/// A queue of messages with its drain mode, `PendingMessageQueue`.
#[derive(Debug)]
struct PendingMessageQueue {
    messages: Vec<AgentMessage>,
    mode: QueueMode,
}

impl PendingMessageQueue {
    fn new(mode: QueueMode) -> Self {
        Self {
            messages: Vec::new(),
            mode,
        }
    }

    fn enqueue(&mut self, message: AgentMessage) {
        self.messages.push(message);
    }

    fn has_items(&self) -> bool {
        !self.messages.is_empty()
    }

    /// The messages one drain point would deliver, without consuming them.
    fn peek(&self) -> Vec<AgentMessage> {
        match self.mode {
            QueueMode::All => self.messages.clone(),
            QueueMode::OneAtATime => self.messages.first().cloned().into_iter().collect(),
        }
    }

    fn drain(&mut self) -> Vec<AgentMessage> {
        let drained = self.peek();
        self.messages.drain(..drained.len());
        drained
    }

    fn clear(&mut self) {
        self.messages.clear();
    }
}

/// The mutable state: the public state, plus the queues only `Agent` touches.
struct AgentInner {
    messages: Vec<AgentMessage>,
    tools: Vec<Arc<dyn AgentTool>>,
    model: Model,
    thinking_level: Option<ThinkingLevel>,
    is_streaming: bool,
    streaming_message: Option<AgentMessage>,
    pending_tool_calls: Vec<String>,
    error_message: Option<String>,
}

/// A listener: awaited after the state is reduced, and given the run's cancellation signal.
pub type AgentListener = Arc<
    dyn Fn(
            AgentEvent,
            CancelToken,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

/// The hooks `Agent` hands the loop: the caller's, with the queues wrapped around the two message
/// hooks, `createLoopConfig`'s wrapper.
struct AgentRunHooks {
    inner: Arc<dyn AgentHooks>,
    steering: Arc<Mutex<PendingMessageQueue>>,
    follow_up: Arc<Mutex<PendingMessageQueue>>,
    /// `continue()` from an assistant tail has already drained steering into a prompt run, so the
    /// next startup poll must return nothing - otherwise one-at-a-time mode would deliver it twice.
    skip_initial_steering_poll: AtomicBool,
}

#[async_trait]
impl AgentHooks for AgentRunHooks {
    fn convert_to_llm(&self, messages: &[AgentMessage]) -> Vec<Message> {
        self.inner.convert_to_llm(messages)
    }

    async fn transform_context(
        &self,
        messages: Vec<AgentMessage>,
        signal: &CancelToken,
    ) -> Vec<AgentMessage> {
        self.inner.transform_context(messages, signal).await
    }

    async fn get_api_key(&self, provider: &str) -> Option<String> {
        self.inner.get_api_key(provider).await
    }

    async fn finish_turn(
        &self,
        turn: &AgentTurnContext,
        signal: &CancelToken,
    ) -> Option<TurnDecision> {
        self.inner.finish_turn(turn, signal).await
    }

    async fn prepare_request(
        &self,
        request: &PrepareRequestContext,
        signal: &CancelToken,
    ) -> Option<AgentRequestUpdate> {
        self.inner.prepare_request(request, signal).await
    }

    async fn prepare_next_turn(
        &self,
        turn: &AgentTurnContext,
        signal: &CancelToken,
    ) -> Option<AgentLoopTurnUpdate> {
        self.inner.prepare_next_turn(turn, signal).await
    }

    async fn get_steering_messages(&self) -> Vec<AgentMessage> {
        if self
            .skip_initial_steering_poll
            .swap(false, Ordering::Relaxed)
        {
            return Vec::new();
        }
        self.steering
            .lock()
            .expect("the steering queue is never poisoned")
            .drain()
    }

    async fn get_follow_up_messages(&self) -> Vec<AgentMessage> {
        self.follow_up
            .lock()
            .expect("the follow-up queue is never poisoned")
            .drain()
    }
}

/// Stateful wrapper around the low-level loop, the port of `Agent`.
pub struct Agent {
    inner: Mutex<AgentInner>,
    listeners: Arc<Mutex<Vec<Option<AgentListener>>>>,
    next_listener_id: AtomicUsize,
    /// The cancellation token of the run in flight.
    active_signal: Mutex<Option<CancelToken>>,
    /// Set while a run is in flight, so a second entry point is refused synchronously.
    active: AtomicBool,
    stream_fn: Arc<dyn StreamFn>,
    hooks: Arc<dyn AgentHooks>,
    tool_hooks: Arc<dyn ToolCallHooks>,
    options: SimpleStreamOptions,
    identity: Option<ClientIdentity>,
    tool_execution: ToolExecutionMode,
    /// The steer and follow-up queues, shared with each run's hooks.
    steering: Arc<Mutex<PendingMessageQueue>>,
    follow_up: Arc<Mutex<PendingMessageQueue>>,
    clock: Arc<dyn Clock>,
}

impl Agent {
    /// An agent from options.
    ///
    /// The initial state's `system_prompt` and `tools` become the leading system message unless the
    /// transcript already starts with one - `createInitialSystemMessage`'s rule, which is what lets a
    /// caller resume a stored session by passing its messages.
    #[must_use]
    pub fn new(options: AgentOptions) -> Self {
        let AgentOptions {
            initial_state,
            stream_fn,
            hooks,
            tool_hooks,
            options: stream_options,
            identity,
            tool_execution,
            steering_mode,
            follow_up_mode,
            session_id,
            thinking_budgets,
            transport,
            max_retry_delay_ms,
            clock,
        } = options;

        let tools = initial_state.tools;
        let mut messages = initial_state.messages;
        let declarations: Vec<dpi_ai_core::Tool> = tools
            .iter()
            .map(|tool| to_tool_declaration(&tool.declaration()))
            .collect();
        let initial_message = dpi_ai_core::create_initial_system_message(
            initial_state.system_prompt.as_deref(),
            Some(&declarations),
        );
        let starts_with_system = messages
            .first()
            .is_some_and(|message| message.role() == "system");
        if !starts_with_system {
            if let Some(message) = initial_message {
                messages.insert(0, AgentMessage::system(message));
            }
        }

        // The transport-level members the original forwards from `AgentOptions` into every request.
        // A caller that set them on `options` keeps that value: the original's spread order puts
        // `Agent`'s fields in the loop config, which is what these fall back to.
        let mut options = stream_options;
        options.thinking_budgets = options.thinking_budgets.or(thinking_budgets);
        options.transport = options.transport.or(Some(transport));
        options.session_id = options.session_id.or(session_id);
        options.max_retry_delay_ms = options.max_retry_delay_ms.or(max_retry_delay_ms);

        Self {
            inner: Mutex::new(AgentInner {
                messages,
                tools,
                model: initial_state.model.unwrap_or_else(default_model),
                thinking_level: initial_state.thinking_level,
                is_streaming: false,
                streaming_message: None,
                pending_tool_calls: Vec::new(),
                error_message: None,
            }),
            listeners: Arc::new(Mutex::new(Vec::new())),
            next_listener_id: AtomicUsize::new(0),
            active_signal: Mutex::new(None),
            active: AtomicBool::new(false),
            stream_fn,
            hooks,
            tool_hooks,
            options,
            identity,
            tool_execution,
            steering: Arc::new(Mutex::new(PendingMessageQueue::new(steering_mode))),
            follow_up: Arc::new(Mutex::new(PendingMessageQueue::new(follow_up_mode))),
            clock,
        }
    }

    /// An agent whose transport comes from a slot, or [`AgentError::NoDefaultStreamFn`].
    ///
    /// This is where the original's `Agent` consults `getDefaultStreamFn`; a caller that already has a
    /// transport passes it in [`AgentOptions`].
    pub fn from_slot(
        options: AgentOptions,
        slot: &crate::StreamFnSlot,
    ) -> Result<Self, AgentError> {
        let stream_fn = slot.get()?;
        Ok(Self::new(AgentOptions {
            stream_fn,
            ..options
        }))
    }

    /// Subscribes a listener; dropping the returned handle unsubscribes it.
    ///
    /// Listeners are awaited in subscription order and are part of a run's settlement. Each receives the
    /// run's cancellation signal.
    pub fn subscribe<F, Fut>(&self, listener: F) -> Subscription
    where
        F: Fn(AgentEvent, CancelToken) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let id = self.next_listener_id.fetch_add(1, Ordering::Relaxed);
        let mut listeners = self.listeners.lock().expect("listeners are never poisoned");
        // Ids are monotonic, so a slot is appended in subscription order and its index is its order.
        listeners.push(Some(Arc::new(move |event, signal| {
            Box::pin(listener(event, signal))
        })));
        Subscription {
            id,
            listeners: Arc::clone(&self.listeners),
        }
    }

    /// The current state.
    #[must_use]
    pub fn state(&self) -> AgentState {
        let inner = self.inner.lock().expect("agent state is never poisoned");
        AgentState {
            system_prompt: get_current_system_prompt(&llm_messages(&inner.messages)),
            model: inner.model.clone(),
            thinking_level: inner.thinking_level,
            tools: inner.tools.clone(),
            messages: inner.messages.clone(),
            is_streaming: inner.is_streaming,
            streaming_message: inner.streaming_message.clone(),
            pending_tool_calls: inner.pending_tool_calls.clone(),
            error_message: inner.error_message.clone(),
        }
    }

    /// The transcript.
    #[must_use]
    pub fn messages(&self) -> Vec<AgentMessage> {
        self.inner
            .lock()
            .expect("agent state is never poisoned")
            .messages
            .clone()
    }

    /// Replaces the transcript.
    pub fn set_messages(&self, messages: Vec<AgentMessage>) {
        self.inner
            .lock()
            .expect("agent state is never poisoned")
            .messages = messages;
    }

    /// The executable tools.
    #[must_use]
    pub fn tools(&self) -> Vec<Arc<dyn AgentTool>> {
        self.inner
            .lock()
            .expect("agent state is never poisoned")
            .tools
            .clone()
    }

    /// Replaces the executable tools.
    ///
    /// The difference from what the transcript declares becomes a system message before the next
    /// request, by [`crate::declare_tool_changes`].
    pub fn set_tools(&self, tools: Vec<Arc<dyn AgentTool>>) {
        self.inner
            .lock()
            .expect("agent state is never poisoned")
            .tools = tools;
    }

    /// The model future turns use.
    #[must_use]
    pub fn model(&self) -> Model {
        self.inner
            .lock()
            .expect("agent state is never poisoned")
            .model
            .clone()
    }

    /// Replaces the model for future turns.
    pub fn set_model(&self, model: Model) {
        self.inner
            .lock()
            .expect("agent state is never poisoned")
            .model = model;
    }

    /// The reasoning level future turns ask for.
    #[must_use]
    pub fn thinking_level(&self) -> Option<ThinkingLevel> {
        self.inner
            .lock()
            .expect("agent state is never poisoned")
            .thinking_level
    }

    /// Replaces the reasoning level for future turns.
    pub fn set_thinking_level(&self, level: Option<ThinkingLevel>) {
        self.inner
            .lock()
            .expect("agent state is never poisoned")
            .thinking_level = level;
    }

    /// A session id forwarded to providers, which the original exposes as a getter/setter pair.
    #[must_use]
    pub fn session_id(&self) -> Option<String> {
        self.options.session_id.clone()
    }

    /// Replaces the session id future requests carry.
    pub fn set_session_id(&mut self, session_id: Option<String>) {
        self.options.session_id = session_id;
    }

    /// The identity merged over the default for every request.
    #[must_use]
    pub fn identity(&self) -> Option<ClientIdentity> {
        self.identity.clone()
    }

    /// Replaces the identity future requests carry.
    pub fn set_identity(&mut self, identity: Option<ClientIdentity>) {
        self.identity = identity;
    }

    /// The transport every run uses.
    #[must_use]
    pub fn stream_fn(&self) -> Arc<dyn StreamFn> {
        Arc::clone(&self.stream_fn)
    }

    /// How queued steering messages are drained.
    #[must_use]
    pub fn steering_mode(&self) -> QueueMode {
        self.steering
            .lock()
            .expect("the steering queue is never poisoned")
            .mode
    }

    /// Sets the steering drain mode.
    pub fn set_steering_mode(&self, mode: QueueMode) {
        self.steering
            .lock()
            .expect("the steering queue is never poisoned")
            .mode = mode;
    }

    /// How queued follow-up messages are drained.
    #[must_use]
    pub fn follow_up_mode(&self) -> QueueMode {
        self.follow_up
            .lock()
            .expect("the follow-up queue is never poisoned")
            .mode
    }

    /// Sets the follow-up drain mode.
    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        self.follow_up
            .lock()
            .expect("the follow-up queue is never poisoned")
            .mode = mode;
    }

    /// Queues a message to inject after the current turn's tool calls.
    pub fn steer(&self, message: AgentMessage) {
        self.steering
            .lock()
            .expect("the steering queue is never poisoned")
            .enqueue(message);
    }

    /// Queues a message to run only after the agent would otherwise stop.
    pub fn follow_up(&self, message: AgentMessage) {
        self.follow_up
            .lock()
            .expect("the follow-up queue is never poisoned")
            .enqueue(message);
    }

    /// Removes every queued steering message.
    pub fn clear_steering_queue(&self) {
        self.steering
            .lock()
            .expect("the steering queue is never poisoned")
            .clear();
    }

    /// Removes every queued follow-up message.
    pub fn clear_follow_up_queue(&self) {
        self.follow_up
            .lock()
            .expect("the follow-up queue is never poisoned")
            .clear();
    }

    /// Removes every queued message.
    pub fn clear_all_queues(&self) {
        self.clear_steering_queue();
        self.clear_follow_up_queue();
    }

    /// Whether either queue holds a message.
    #[must_use]
    pub fn has_queued_messages(&self) -> bool {
        self.steering
            .lock()
            .expect("the steering queue is never poisoned")
            .has_items()
            || self
                .follow_up
                .lock()
                .expect("the follow-up queue is never poisoned")
                .has_items()
    }

    /// The messages the next drain point would deliver, without consuming them.
    #[must_use]
    pub fn peek_queued_messages(&self) -> Vec<AgentMessage> {
        let steering = self
            .steering
            .lock()
            .expect("the steering queue is never poisoned")
            .peek();
        if !steering.is_empty() {
            return steering;
        }
        self.follow_up
            .lock()
            .expect("the follow-up queue is never poisoned")
            .peek()
    }

    /// The cancellation signal of the run in flight, if any.
    #[must_use]
    pub fn signal(&self) -> Option<CancelToken> {
        self.active_signal
            .lock()
            .expect("the active signal is never poisoned")
            .clone()
    }

    /// Cancels the run in flight, if any. Idempotent, and a no-op when idle.
    pub fn abort(&self) {
        if let Some(signal) = self.signal() {
            signal.cancel();
        }
    }

    /// Whether a run is in flight.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Waits until the run in flight, if any, has settled, including its listeners.
    ///
    /// A caller that awaits [`Agent::prompt`] or [`Agent::continue_run`] is already idle when they
    /// return. This is for a caller that started the run on another task: it polls, which is what
    /// awaiting the original's `activeRun.promise` did.
    pub async fn wait_for_idle(&self) {
        while self.is_streaming() {
            tokio::task::yield_now().await;
        }
    }

    /// Clears the conversation while keeping the replayed prompt and tool baseline.
    ///
    /// Fails while a run is in flight: resetting mid-run would leave the loop appending to a transcript
    /// nobody holds.
    pub fn reset(&self) -> Result<(), AgentError> {
        if self.is_streaming() {
            return Err(AgentError::ResetWhileStreaming);
        }
        let mut inner = self.inner.lock().expect("agent state is never poisoned");
        let baseline = get_current_system_message(&llm_messages(&inner.messages));
        inner.messages = baseline.map(AgentMessage::system).into_iter().collect();
        inner.is_streaming = false;
        inner.streaming_message = None;
        inner.pending_tool_calls.clear();
        inner.error_message = None;
        drop(inner);
        self.clear_all_queues();
        Ok(())
    }

    /// Starts a new prompt from one message.
    ///
    /// The original also takes a bare string and `(text, images)`; those are
    /// [`AgentMessage::user_text`] and [`AgentMessage::user_with_images`] here. Fails while a run is in
    /// flight - the caller should [`Agent::steer`] or [`Agent::follow_up`] instead.
    pub async fn prompt(&self, message: AgentMessage) -> Result<(), AgentError> {
        self.prompt_messages(vec![message]).await
    }

    /// Starts a new prompt from a batch of messages.
    pub async fn prompt_messages(&self, messages: Vec<AgentMessage>) -> Result<(), AgentError> {
        if self.active.swap(true, Ordering::SeqCst) {
            return Err(AgentError::PromptWhileStreaming);
        }
        self.run_prompt_messages(messages, false).await
    }

    /// Continues from the current transcript.
    ///
    /// The last message must be a user or tool-result message. From an assistant tail a queued steering
    /// message is run as the next prompt, then a queued follow-up, and only then is the continuation
    /// refused - the original's recovery order.
    pub async fn continue_run(&self) -> Result<(), AgentError> {
        if self.active.swap(true, Ordering::SeqCst) {
            return Err(AgentError::ContinueWhileStreaming);
        }

        let (last_role, all_system) = {
            let inner = self.inner.lock().expect("agent state is never poisoned");
            let last_role = inner
                .messages
                .last()
                .map(|message| message.role().to_string());
            let all_system = inner
                .messages
                .iter()
                .all(|message| message.role() == "system");
            (last_role, all_system)
        };
        if last_role.is_none() || all_system {
            self.active.store(false, Ordering::SeqCst);
            return Err(AgentError::NothingToContinue);
        }

        if last_role.as_deref() == Some("assistant") {
            let steering = self
                .steering
                .lock()
                .expect("the steering queue is never poisoned")
                .drain();
            if !steering.is_empty() {
                return self.run_prompt_messages(steering, true).await;
            }
            let follow_ups = self
                .follow_up
                .lock()
                .expect("the follow-up queue is never poisoned")
                .drain();
            if !follow_ups.is_empty() {
                return self.run_prompt_messages(follow_ups, false).await;
            }
            self.active.store(false, Ordering::SeqCst);
            return Err(AgentError::ContinueFromAssistant);
        }

        self.run_continuation().await
    }

    /// Builds a prompt run and drives it.
    async fn run_prompt_messages(
        &self,
        messages: Vec<AgentMessage>,
        skip_initial_steering_poll: bool,
    ) -> Result<(), AgentError> {
        let (context, config) = self.snapshot(skip_initial_steering_poll);
        let signal = self.begin_run();
        let outcome = {
            let sink = self.sink(&signal);
            run_agent_loop(
                messages,
                context,
                config,
                self.clock.as_ref(),
                &sink,
                &signal,
                self.stream_fn.as_ref(),
            )
            .await
        };
        let _ = outcome;
        self.end_run();
        Ok(())
    }

    /// Builds a continuation run and drives it.
    async fn run_continuation(&self) -> Result<(), AgentError> {
        let (context, config) = self.snapshot(false);
        let signal = self.begin_run();
        let outcome = {
            let sink = self.sink(&signal);
            run_agent_loop_continue(
                context,
                config,
                self.clock.as_ref(),
                &sink,
                &signal,
                self.stream_fn.as_ref(),
            )
            .await
        };
        self.end_run();
        match outcome {
            Ok(_) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// A sink that reduces each event into state and awaits the listeners.
    ///
    /// The closure borrows `&self`, so it is `EventSink<'_>` for the run's duration and needs no `Arc`
    /// or `'static`.
    fn sink<'a>(&'a self, signal: &'a CancelToken) -> EventSink<'a> {
        EventSink::new(move |event| {
            Box::pin(async move {
                self.process_event(event, signal).await;
            })
        })
    }

    /// The context and loop config for a run, `createContextSnapshot` and `createLoopConfig`.
    fn snapshot(&self, skip_initial_steering_poll: bool) -> (AgentContext, AgentLoopConfig) {
        let inner = self.inner.lock().expect("agent state is never poisoned");
        let context = AgentContext {
            messages: inner.messages.clone(),
            tools: inner.tools.clone(),
        };
        let hooks: Arc<dyn AgentHooks> = Arc::new(AgentRunHooks {
            inner: Arc::clone(&self.hooks),
            steering: Arc::clone(&self.steering),
            follow_up: Arc::clone(&self.follow_up),
            skip_initial_steering_poll: AtomicBool::new(skip_initial_steering_poll),
        });
        let mut options = self.options.clone();
        options.reasoning = inner.thinking_level;
        let config = AgentLoopConfig {
            model: inner.model.clone(),
            hooks,
            options,
            identity: self.identity.clone(),
            tool_execution: self.tool_execution,
            tool_hooks: Arc::clone(&self.tool_hooks),
        };
        (context, config)
    }

    /// Marks a run active and returns its cancellation signal.
    fn begin_run(&self) -> CancelToken {
        let signal = CancelToken::new();
        {
            let mut inner = self.inner.lock().expect("agent state is never poisoned");
            inner.is_streaming = true;
            inner.streaming_message = None;
            inner.error_message = None;
        }
        *self
            .active_signal
            .lock()
            .expect("the active signal is never poisoned") = Some(signal.clone());
        signal
    }

    /// Clears the run's live state, which is when the agent becomes idle.
    fn end_run(&self) {
        {
            let mut inner = self.inner.lock().expect("agent state is never poisoned");
            inner.is_streaming = false;
            inner.streaming_message = None;
            inner.pending_tool_calls.clear();
        }
        *self
            .active_signal
            .lock()
            .expect("the active signal is never poisoned") = None;
        self.active.store(false, Ordering::SeqCst);
    }

    /// Reduces one event into state, then awaits every listener.
    async fn process_event(&self, event: AgentEvent, signal: &CancelToken) {
        {
            let mut inner = self.inner.lock().expect("agent state is never poisoned");
            match &event {
                AgentEvent::MessageStart { message } => {
                    inner.streaming_message = Some(message.clone());
                }
                AgentEvent::MessageUpdate { message, .. } => {
                    inner.streaming_message = Some(message.clone());
                }
                AgentEvent::MessageEnd { message } => {
                    inner.streaming_message = None;
                    inner.messages.push(message.clone());
                }
                AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                    if !inner.pending_tool_calls.contains(tool_call_id) {
                        inner.pending_tool_calls.push(tool_call_id.clone());
                    }
                }
                AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                    inner
                        .pending_tool_calls
                        .retain(|pending| pending != tool_call_id);
                }
                AgentEvent::TurnEnd { message, .. } => {
                    if let Some(assistant) = message.as_assistant() {
                        if let Some(error) = &assistant.error_message {
                            inner.error_message = Some(error.clone());
                        }
                    }
                }
                AgentEvent::AgentEnd { .. } => {
                    inner.streaming_message = None;
                }
                _ => {}
            }
        }

        let listeners: Vec<AgentListener> = self
            .listeners
            .lock()
            .expect("listeners are never poisoned")
            .iter()
            .flatten()
            .cloned()
            .collect();
        for listener in listeners {
            listener(event.clone(), signal.clone()).await;
        }
    }
}

/// The LLM messages of a transcript, which is what the transcript helpers replay.
fn llm_messages(messages: &[AgentMessage]) -> Vec<Message> {
    messages
        .iter()
        .filter_map(|message| message.as_message().cloned())
        .collect()
}

/// A subscription handle; dropping it removes the listener.
///
/// A Rust closure cannot be removed by comparison - two closures are never equal - so the handle
/// carries the slot the listener was pushed into. Dropping the agent first is fine: the handle holds
/// an `Arc` of the listener list, so the list outlives the agent and the removal is a no-op on a list
/// nobody reads.
pub struct Subscription {
    id: usize,
    listeners: Arc<Mutex<Vec<Option<AgentListener>>>>,
}

impl Subscription {
    /// Removes the listener now.
    pub fn unsubscribe(self) {
        // `Drop` does the same; taking `self` keeps the intent explicit at the call site.
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Ok(mut listeners) = self.listeners.lock() {
            if let Some(slot) = listeners.get_mut(self.id) {
                *slot = None;
            }
        }
    }
}

/// The model thinking level `"off"`, for a caller recording a level by hand.
#[must_use]
pub fn off_level() -> ModelThinkingLevel {
    ModelThinkingLevel::Off
}
