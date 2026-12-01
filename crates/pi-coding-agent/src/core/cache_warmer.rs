// Keeping one prompt cache entry alive: `core/cache-warmer.ts`.
//
// A prompt cache entry expires on a timer the provider keeps. Re-sending the last request before it
// expires resets that timer, and a re-send capped at one output token costs a cache read plus a single
// output token - far less than the next real request pays to write the cache again. This module owns
// the schedule; the arithmetic is `pi_ai::cache_warming`'s.
//
// Five rules decide what a host observes:
//
//   * **A refresh is armed at 90% of the entry's lifetime**, and only while `is_current` holds: a
//     model switch or a rewritten transcript means the request no longer describes the branch, so a
//     refresh would warm an entry nothing reads.
//   * **A late refresh is abandoned.** A timer can run late after a sleep or a blocked event loop, so
//     the deadline keeps half of the planned pre-expiry margin for that delay and for dispatch. A
//     refresh past it is likely a full-price cache write rather than a warm, and nothing is sent.
//   * **Two safety limits end warming**: one hour from the request that started it, and thirty
//     minutes once the agent settles.
//   * **An extension may override one decision.** Its failure falls back to pi's own answer, and an
//     override that contradicts the economics is recorded so `/session` can say who decided.
//   * **A refresh never affects the agent run.** A refused stream, a failed request, a missing entry:
//     all best-effort, all swallowed.
//
// ## Shape differences from the original
//
//   * **Time is injected.** `Date.now()` becomes a [`Clock`] and `setTimeout`/`clearTimeout` become
//     [`CacheWarmerScheduler`], so a test drives the exact schedule without a real timer. The state
//     machine is otherwise unchanged, including the order of its checks.
//   * **The run identity is a generation number.** `this.run === run` compares two object references;
//     a value behind a lock cannot be compared that way, so every armed run carries a generation and
//     every callback checks it.
//   * **`timer.unref?.()` has no counterpart.** A tokio task does not keep a process alive.
//   * **The request's hooks are carried beside its options.** The original's `signal` and callbacks
//     live inside one option object; here a signal is a [`RequestHooks`] member (see `pi-ai-core`'s
//     note), so [`CacheWarmRequest`] holds both and the refresh replaces `cancel` in the hooks.
//   * **`evaluate` reads the clock from the injected one**, so `status` stays synchronous and a
//     refresh and a status read never disagree about "now".

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

/// Re-exported so the extension seam can name the action without reaching into `pi_ai`.
pub use pi_ai::cache_warming::CacheWarmingAction;
pub use pi_ai::cache_warming::CacheWarmingDecision as CacheWarmingDecisionModel;

use pi_ai::cache_warming::{
    CACHE_WARMING_MAX_AGE_MS, CACHE_WARMING_MAX_IDLE_AGE_MS,
    CACHE_WARMING_MINIMUM_EXPECTED_SAVINGS, CacheWarmingDecision, CacheWarmingPhase,
    evaluate_cache_warming, get_cache_warming_delay_ms, get_cache_warming_request_options,
    get_prompt_cache_ttl_ms, is_cache_warming_replayable,
};
use pi_ai_core::model::CacheRetention;
use pi_ai_core::{
    AssistantMessage, CancelToken, Context, Model, RequestHooks, SimpleStreamOptions, StopReason,
    Usage,
};

use crate::core::agent_session::seams::{Clock, SessionEntry};

/// The warming profile, `CacheWarmingMode`.
///
/// `off` disables warming, `streaming` warms only while the agent run that wrote the entry is still
/// active, and `idle` also warms between runs. The setting is global because each refresh costs
/// money, which is why it is not per session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheWarmingMode {
    /// No warming at all.
    Off,
    /// Warm only while the agent run is active.
    Streaming,
    /// Warm after the run settles too, within the idle safety limit.
    Idle,
}

/// The modes a settings file may spell, in the original's order.
pub const CACHE_WARMING_MODES: [CacheWarmingMode; 3] = [
    CacheWarmingMode::Off,
    CacheWarmingMode::Streaming,
    CacheWarmingMode::Idle,
];

impl CacheWarmingMode {
    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Streaming => "streaming",
            Self::Idle => "idle",
        }
    }

    /// The mode a stored value names, or `None` for one this enum does not have.
    ///
    /// A settings file is a trust boundary, so an unknown value is reported rather than guessed at;
    /// `getCacheWarmingMode` then falls back to the default.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "streaming" => Some(Self::Streaming),
            "idle" => Some(Self::Idle),
            _ => None,
        }
    }

    /// The mode a stored value names, defaulting to `"idle"` as `SETTINGS_DEFAULTS.cacheWarming`
    /// does, `getCacheWarmingMode`'s fallback.
    #[must_use]
    pub fn from_setting(value: Option<&str>) -> Self {
        value.and_then(Self::parse).unwrap_or_else(|| {
            Self::parse(crate::settings_defaults::SETTINGS_DEFAULTS.cache_warming)
                .unwrap_or(Self::Idle)
        })
    }
}

/// A future the scheduler drives.
pub type CacheWarmerFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// A timer the warmer armed, `ReturnType<typeof setTimeout>`.
pub trait CacheWarmerTimer: Send + Sync {
    /// Cancels it, `clearTimeout`.
    fn clear(&self);
}

/// The timer handle [`CacheWarmerScheduler::schedule`] answers with.
pub type CacheWarmerTimerHandle = Arc<dyn CacheWarmerTimer>;

/// What the warmer needs from its timer, `setTimeout`.
///
/// The callback answers a future rather than running inline because a refresh awaits the provider:
/// the tokio implementation spawns it, and a test implementation records it and drives it itself.
/// `schedule` must not run the callback before returning; a real timer cannot, and the warmer installs
/// the returned handle while holding its lock.
pub trait CacheWarmerScheduler: Send + Sync {
    /// Arms `callback` to run `delay_ms` from now.
    fn schedule(
        &self,
        delay_ms: f64,
        callback: Arc<dyn Fn() -> CacheWarmerFuture + Send + Sync>,
    ) -> CacheWarmerTimerHandle;
}

/// The reference scheduler: a detached tokio task per timer.
///
/// `setTimeout(...).unref()` has no counterpart, because a task does not keep a process alive.
/// [`CacheWarmerScheduler::schedule`] therefore needs an ambient tokio runtime, which every host of
/// this crate already supplies.
#[derive(Clone, Copy, Debug, Default)]
pub struct TokioCacheWarmerScheduler;

impl CacheWarmerScheduler for TokioCacheWarmerScheduler {
    fn schedule(
        &self,
        delay_ms: f64,
        callback: Arc<dyn Fn() -> CacheWarmerFuture + Send + Sync>,
    ) -> CacheWarmerTimerHandle {
        let cancel = CancelToken::new();
        let token = cancel.clone();
        tokio::spawn(async move {
            let millis = if delay_ms.is_finite() && delay_ms > 0.0 {
                delay_ms
            } else {
                0.0
            };
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs_f64(millis / 1000.0)) => {}
                () = crate::abort::wait_for_cancel(&token) => return,
            }
            if !token.is_cancelled() {
                callback().await;
            }
        });
        Arc::new(TimerCancel(cancel))
    }
}

/// The handle of a [`TokioCacheWarmerScheduler`] timer.
struct TimerCancel(CancelToken);

impl CacheWarmerTimer for TimerCancel {
    fn clear(&self) {
        self.0.cancel();
    }
}

/// What the warmer needs from the model runtime: `streamSimple(...).result()`.
///
/// `Err` is a thrown request, which the original catches and ignores.
#[async_trait::async_trait]
pub trait CacheWarmStreamer: Send + Sync {
    /// Sends one refresh and answers its terminal message.
    async fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: &SimpleStreamOptions,
        hooks: &RequestHooks,
    ) -> Result<AssistantMessage, String>;
}

/// What the warmer needs from the session store: `getBranch` and `appendUsage`.
pub trait CacheWarmSession: Send + Sync {
    /// The entries from the root to the current leaf, which is where the prompt size comes from.
    fn branch(&self) -> Vec<SessionEntry>;

    /// Records a refresh's usage and returns the entry it wrote.
    fn append_usage(
        &self,
        kind: &str,
        provider: &str,
        model: &str,
        usage: &Usage,
        note: Option<&str>,
    ) -> WarmUsageEntry;
}

/// The store half of a warmer: `getBranch` and `appendUsage` over a session store.
///
/// The warmer lives in the session's own dependencies, so it takes this by value rather than a
/// handle to the session: there is nothing it needs from the session that the store does not hold.
pub struct StoreWarmSession {
    store: Arc<dyn crate::core::agent_session::seams::SessionStore>,
}

impl StoreWarmSession {
    /// A warmer's view of `store`.
    #[must_use]
    pub fn new(store: Arc<dyn crate::core::agent_session::seams::SessionStore>) -> Self {
        Self { store }
    }
}

impl CacheWarmSession for StoreWarmSession {
    fn branch(&self) -> Vec<SessionEntry> {
        self.store.branch()
    }

    fn append_usage(
        &self,
        kind: &str,
        provider: &str,
        model: &str,
        usage: &Usage,
        note: Option<&str>,
    ) -> WarmUsageEntry {
        self.store.append_usage(kind, provider, model, usage, note)
    }
}

/// The transport half of a warmer: one refresh through the session's own `StreamFn`.
///
/// `RequestHooks` has no slot on [`pi_agent::StreamFn`] - that seam takes only the model, the
/// transcript and the options - so a refresh cannot be cancelled mid-request here. The warmer still
/// drops the entry it gets back, but the request itself runs to completion.
pub struct StreamWarmStreamer {
    stream: Arc<dyn pi_agent::StreamFn>,
}

impl StreamWarmStreamer {
    /// A warmer's view of `stream`.
    #[must_use]
    pub fn new(stream: Arc<dyn pi_agent::StreamFn>) -> Self {
        Self { stream }
    }
}

#[async_trait::async_trait]
impl CacheWarmStreamer for StreamWarmStreamer {
    async fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: &SimpleStreamOptions,
        _hooks: &RequestHooks,
    ) -> Result<AssistantMessage, String> {
        let transcript = pi_ai_core::normalize_context(context.clone());
        let stream = self.stream.stream(model, transcript, options.clone()).await;
        let events = pi_ai::stream::collect_events(&stream).await;
        match events.last() {
            Some(pi_ai_core::stream::AssistantMessageEvent::Done { message, .. }) => {
                Ok(message.clone())
            }
            Some(pi_ai_core::stream::AssistantMessageEvent::Error { error, .. }) => Err(error
                .error_message
                .clone()
                .unwrap_or_else(|| "the refresh failed".to_owned())),
            _ => Err("the refresh ended without a terminal event".to_owned()),
        }
    }
}

/// The agent handle the `is_current` check reads.
///
/// The wrapper is built before the agent exists, so the handle is a slot filled immediately after
/// construction; a `Weak` because the warmer lives inside the session's dependencies and a strong
/// reference would close the cycle.
pub type AgentSlot = Arc<Mutex<std::sync::Weak<pi_agent::Agent>>>;

/// One message's identity for `cacheContextIsCurrent`: its timestamp, or `None` for an app message,
/// whose only stable identity is its position.
type Prefix = Vec<Option<pi_ai_core::JsNumber>>;

/// `cacheContextIsCurrent`: the request's messages are still a prefix of the transcript's, and the
/// model is still the one the request used.
///
/// The transcript may grow after a request - more turns, a tool result - and the cached entry still
/// matches, which is why a prefix is enough. It may also be replaced by a fork or an edit, and then
/// warming the old entry would pay for a cache nobody reads; the timestamps catch that.
fn cache_context_is_current(
    agent: &AgentSlot,
    provider: &str,
    model_id: &str,
    prefix: &Prefix,
) -> bool {
    let Ok(slot) = agent.lock() else {
        return false;
    };
    let Some(agent) = slot.upgrade() else {
        return false;
    };
    drop(slot);
    let current_model = agent.model();
    if current_model.provider.as_str() != provider || current_model.id != model_id {
        return false;
    }
    let current = agent.messages();
    if current.len() < prefix.len() {
        return false;
    }
    current
        .iter()
        .zip(prefix)
        .all(|(message, expected)| match (message, expected) {
            (pi_agent::AgentMessage::Llm(message), Some(timestamp)) => {
                message.timestamp() == timestamp
            }
            (pi_agent::AgentMessage::Custom(_), None) => true,
            _ => false,
        })
}

/// The transcript-shaped context a refresh replays, from the `Context` the request carried.
///
/// `StreamFn` hands the wrapper a [`pi_ai_core::TranscriptContext`] - the prompt and tools folded into
/// a leading system message - while a refresh wants the [`Context`] form it can resend unchanged.
fn context_of_transcript(transcript: &pi_ai_core::TranscriptContext) -> Context {
    Context {
        system_prompt: Some(pi_ai_core::get_current_system_prompt(&transcript.messages)),
        messages: pi_ai_core::without_initial_system_message(&transcript.messages),
        tools: Some(pi_ai_core::get_current_tools(&transcript.messages)),
        extra: pi_ai_core::Extra::new(),
    }
}

/// The transport wrapper `core/sdk.ts` installs: a session request arms the warmer before it streams.
///
/// Only the session's own requests replace the prompt cache entry, which is why compaction and
/// summarizer requests - which carry their own routing ids - are left alone.
pub struct WarmingStream {
    inner: Arc<dyn pi_agent::StreamFn>,
    warmer: Arc<dyn crate::core::agent_session::seams::CacheWarmer>,
    agent: AgentSlot,
    session_id: String,
}

impl WarmingStream {
    /// Wraps `inner` so a session request arms `warmer` first.
    #[must_use]
    pub fn new(
        inner: Arc<dyn pi_agent::StreamFn>,
        warmer: Arc<dyn crate::core::agent_session::seams::CacheWarmer>,
        agent: AgentSlot,
        session_id: String,
    ) -> Self {
        Self {
            inner,
            warmer,
            agent,
            session_id,
        }
    }
}

#[async_trait::async_trait]
impl pi_agent::StreamFn for WarmingStream {
    async fn stream(
        &self,
        model: &Model,
        context: pi_ai_core::TranscriptContext,
        options: SimpleStreamOptions,
    ) -> pi_ai_core::AssistantMessageEventStream {
        if options.session_id.as_deref() == Some(self.session_id.as_str()) {
            let prefix: Prefix = {
                let slot = self.agent.lock().ok();
                let agent = slot.as_ref().and_then(|slot| slot.upgrade());
                agent.map_or_else(Vec::new, |agent| {
                    agent
                        .messages()
                        .iter()
                        .map(|message| match message {
                            pi_agent::AgentMessage::Llm(message) => {
                                Some(message.timestamp().clone())
                            }
                            pi_agent::AgentMessage::Custom(_) => None,
                        })
                        .collect()
                })
            };
            let agent = Arc::clone(&self.agent);
            let provider = model.provider.as_str().to_owned();
            let model_id = model.id.clone();
            self.warmer.start(
                CacheWarmRequest {
                    model: model.clone(),
                    context: context_of_transcript(&context),
                    options: options.clone(),
                    hooks: RequestHooks::default(),
                },
                Arc::new(move || cache_context_is_current(&agent, &provider, &model_id, &prefix)),
            );
        }
        self.inner.stream(model, context, options).await
    }
}

/// The usage entry a finished refresh appended, as `/session` reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct WarmUsageEntry {
    /// The new entry's id, which `onWarmed` reports.
    pub id: String,
    /// Total dollars the refresh was billed.
    pub total_cost: f64,
    /// The qualifier the entry carries, when it carries one.
    pub note: Option<String>,
}

impl WarmUsageEntry {
    /// The warmer's view of an entry the store just wrote: its id, its billed cost and its note.
    ///
    /// The store holds usage as JSON, so the cost is read back out of `usage.cost.total`; anything
    /// else in the entry is not the warmer's business.
    #[must_use]
    pub fn from_entry(entry: &crate::session_manager::SessionEntry) -> Self {
        let crate::session_manager::SessionEntry::Usage {
            id, usage, note, ..
        } = entry
        else {
            return Self {
                id: String::new(),
                total_cost: 0.0,
                note: None,
            };
        };
        let total_cost = usage
            .get("cost")
            .and_then(|cost| cost.get("total"))
            .and_then(pi_ai_core::JsonValue::as_number)
            .map_or(0.0, |number| number.get());
        Self {
            id: id.clone(),
            total_cost,
            note: note.clone(),
        }
    }
}

/// The decision fired at an extension before each refresh, `CacheWarmingDecisionEvent`.
///
/// Everything else an extension might want (model, idle state, context size) is on the context it
/// already has, which is why the payload is only the numbers the decision was made from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CacheWarmingDecisionEvent {
    /// The dollars this refresh costs.
    pub warm_cost: f64,
    /// The extra dollars the next real request pays if the entry is lost.
    pub miss_cost: f64,
    /// The estimated continuation probability.
    pub continuation_probability: f64,
    /// pi's own answer, which an extension may replace.
    pub action: CacheWarmingAction,
}

/// `"cache_warming_decision"`: the tag the extension event carries.
pub const CACHE_WARMING_DECISION_EVENT: &str = "cache_warming_decision";

/// The decision an extension replaces, `CacheWarmingDecisionEventResult`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheWarmingDecisionEventResult {
    /// The action to take instead of pi's own.
    pub action: Option<CacheWarmingAction>,
}

/// The warmer's state, `CacheWarmingStatus.state`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CacheWarmingState {
    /// Nothing is armed and nothing is in flight.
    #[default]
    Inactive,
    /// A refresh timer is armed at `next_warm_at`.
    Scheduled,
    /// A warm request is in flight.
    Refreshing,
}

impl CacheWarmingState {
    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inactive => "inactive",
            Self::Scheduled => "scheduled",
            Self::Refreshing => "refreshing",
        }
    }
}

/// What `/session` renders, `CacheWarmingStatus`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CacheWarmingStatus {
    /// Which of the three states the warmer is in.
    pub state: CacheWarmingState,
    /// Why nothing is scheduled.
    pub reason: Option<String>,
    /// When the armed refresh fires, in epoch milliseconds.
    pub next_warm_at: Option<f64>,
    /// The pending decision, or the decision that stopped warming.
    pub decision: Option<CacheWarmingDecision>,
    /// True when an extension changed `decision.action`.
    pub extension_override: bool,
}

impl CacheWarmingStatus {
    /// An inactive status with a reason, which is what every stop produces.
    fn stopped(reason: &str) -> Self {
        Self {
            state: CacheWarmingState::Inactive,
            reason: Some(reason.to_owned()),
            ..Self::default()
        }
    }
}

/// The request whose prompt cache entry should be kept warm, exactly as it was sent.
#[derive(Clone, Debug)]
pub struct CacheWarmRequest {
    /// The model the request used.
    pub model: Model,
    /// The request's own context, replayed unchanged.
    pub context: Context,
    /// The request's own options, which the refresh copies.
    pub options: SimpleStreamOptions,
    /// The request's own hooks, whose `cancel` the refresh replaces.
    pub hooks: RequestHooks,
}

/// One armed run, `ActiveRun`.
#[derive(Clone)]
struct ActiveRun {
    request: CacheWarmRequest,
    /// Whether the run still describes the conversation, `isCurrent`.
    is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Which armed run this is, so a stale callback can tell.
    generation: u64,
    ttl_ms: f64,
    delay_ms: f64,
    /// Latest safe time to send this refresh, leaving half the original expiry margin.
    refresh_deadline_at: f64,
    started_at: f64,
    /// The signal a replaced or cancelled run aborts.
    cancel: CancelToken,
    phase: CacheWarmingPhase,
    next_warm_at: f64,
    /// Set while a refresh an extension forced is in flight.
    extension_override: bool,
    /// `None` while a refresh is in flight, which is how `status` tells the two apart.
    timer: Option<CacheWarmerTimerHandle>,
}

/// An extension's answer for one decision, `decide`.
///
/// `Err` is the original's `catch`: the failure falls back to pi's own answer.
pub type DecideFn =
    Arc<dyn Fn(CacheWarmingDecisionEvent) -> CacheWarmingDecisionFuture + Send + Sync>;

/// The future a [`DecideFn`] answers with.
pub type CacheWarmingDecisionFuture =
    Pin<Box<dyn Future<Output = Result<CacheWarmingAction, String>> + Send>>;

/// What a finished refresh reports, `onWarmed`.
pub type WarmedCallback = Arc<dyn Fn(&WarmUsageEntry) + Send + Sync>;

/// The decision function that keeps pi's own answer, the original's default `decide`.
#[must_use]
pub fn keep_decision() -> DecideFn {
    Arc::new(|event| Box::pin(async move { Ok(event.action) }))
}

/// The warmer's mutable state, behind one lock so every read is a consistent snapshot.
struct State {
    run: Option<ActiveRun>,
    /// Why no run is armed, and the decision that stopped warming.
    inactive: CacheWarmingStatus,
    /// Incremented for every armed run.
    next_generation: u64,
    on_warmed: Option<WarmedCallback>,
}

/// The parts a spawned refresh reaches, so a callback holds a `Weak` and not the run.
struct WarmerInner {
    state: Mutex<State>,
    models: Arc<dyn CacheWarmStreamer>,
    session: Arc<dyn CacheWarmSession>,
    get_mode: Arc<dyn Fn() -> CacheWarmingMode + Send + Sync>,
    decide: DecideFn,
    clock: Arc<dyn Clock>,
    scheduler: Arc<dyn CacheWarmerScheduler>,
    /// A weak handle for the timers this warmer arms, set by [`Arc::new_cyclic`].
    self_weak: Weak<WarmerInner>,
}

/// Keeps one prompt cache entry alive by re-sending its request with a one-token output cap before the
/// entry expires, `CacheWarmer`.
///
/// `start` replaces any previous run; warm requests never extend the fixed safety windows. The handle
/// is cheap to clone and every method takes `&self`.
#[derive(Clone)]
pub struct CacheWarmer {
    inner: Arc<WarmerInner>,
}

impl std::fmt::Debug for CacheWarmer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let status = self.status();
        formatter
            .debug_struct("CacheWarmer")
            .field("state", &status.state.as_str())
            .field("reason", &status.reason)
            .finish_non_exhaustive()
    }
}

impl CacheWarmer {
    /// A warmer with no active run, `new CacheWarmer(...)`.
    pub fn new(
        models: Arc<dyn CacheWarmStreamer>,
        session: Arc<dyn CacheWarmSession>,
        get_mode: Arc<dyn Fn() -> CacheWarmingMode + Send + Sync>,
        decide: DecideFn,
        clock: Arc<dyn Clock>,
        scheduler: Arc<dyn CacheWarmerScheduler>,
    ) -> Self {
        Self {
            inner: Arc::new_cyclic(|self_weak| WarmerInner {
                state: Mutex::new(State {
                    run: None,
                    inactive: CacheWarmingStatus::stopped("waiting for first request"),
                    next_generation: 0,
                    on_warmed: None,
                }),
                models,
                session,
                get_mode,
                decide,
                clock,
                scheduler,
                self_weak: self_weak.clone(),
            }),
        }
    }

    /// The status `/session` renders, `get status`.
    #[must_use]
    pub fn status(&self) -> CacheWarmingStatus {
        self.inner.status()
    }

    /// Whether a request is being kept warm, which is `status.state !== "inactive"`.
    #[must_use]
    pub fn is_warming(&self) -> bool {
        self.status().state != CacheWarmingState::Inactive
    }

    /// Registers the callback a warmed entry reaches, `onWarmed =`.
    pub fn set_on_warmed(&self, callback: Option<WarmedCallback>) {
        self.inner.lock().on_warmed = callback;
    }

    /// Keeps the prompt cache entry written by `request` warm while `is_current` holds.
    pub fn start(
        &self,
        request: CacheWarmRequest,
        is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) {
        self.inner.start(request, is_current);
    }

    /// The agent run settled, `onAgentSettled`.
    pub fn on_agent_settled(&self) {
        self.inner.on_agent_settled();
    }

    /// Reconciles an active run after the persisted mode changes, `onModeChanged`.
    pub fn on_mode_changed(&self) {
        self.inner.on_mode_changed();
    }

    /// Stops any warming, `cancel`.
    pub fn cancel(&self) {
        self.inner.stop("inactive", None);
    }
}

impl WarmerInner {
    /// The state lock, with a poisoned guard treated as usable.
    ///
    /// Every field is a plain value, so a panicking refresh cannot leave the state half-updated in a
    /// way a later reader would misread.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The epoch clock in milliseconds.
    fn now_ms(&self) -> f64 {
        self.clock.now_epoch_ms().get()
    }

    /// [`CacheWarmer::status`].
    fn status(&self) -> CacheWarmingStatus {
        if (self.get_mode)() == CacheWarmingMode::Off {
            return CacheWarmingStatus::stopped("cache warming disabled");
        }
        let Some(run) = self.lock().run.clone() else {
            return self.lock().inactive.clone();
        };
        if !(run.is_current)() {
            return CacheWarmingStatus::stopped("conversation context changed");
        }
        let decision = self.evaluate(&run);
        let refreshing = run.timer.is_none();
        if !decision.economics_available && !refreshing {
            return CacheWarmingStatus::stopped("cache economics unavailable");
        }
        CacheWarmingStatus {
            state: if refreshing {
                CacheWarmingState::Refreshing
            } else {
                CacheWarmingState::Scheduled
            },
            reason: None,
            next_warm_at: Some(run.next_warm_at),
            decision: Some(decision),
            extension_override: run.extension_override,
        }
    }

    /// [`CacheWarmer::start`].
    fn start(&self, request: CacheWarmRequest, is_current: Arc<dyn Fn() -> bool + Send + Sync>) {
        self.clear_run();
        let mode = (self.get_mode)();
        if mode == CacheWarmingMode::Off {
            self.stop("cache warming disabled", None);
            return;
        }
        if !is_cache_warming_replayable(&request.model, Some(&request.options)) {
            self.stop("request cannot be replayed safely", None);
            return;
        }
        let Some(ttl_ms) = get_prompt_cache_ttl_ms(&request.model, Some(&request.options)) else {
            let reason = if request.options.cache_retention == Some(CacheRetention::None) {
                "request disabled prompt caching"
            } else {
                "cache lifetime unavailable"
            };
            self.stop(reason, None);
            return;
        };
        let Some(delay_ms) = get_cache_warming_delay_ms(ttl_ms) else {
            self.stop("cache lifetime unavailable", None);
            return;
        };
        let generation = {
            let mut state = self.lock();
            state.next_generation += 1;
            state.next_generation
        };
        let run = ActiveRun {
            request,
            is_current,
            generation,
            ttl_ms,
            delay_ms,
            refresh_deadline_at: 0.0,
            started_at: self.now_ms(),
            cancel: CancelToken::new(),
            phase: CacheWarmingPhase::Streaming,
            next_warm_at: 0.0,
            extension_override: false,
            timer: None,
        };
        self.lock().run = Some(run.clone());
        self.schedule(run);
    }

    /// [`CacheWarmer::on_agent_settled`].
    fn on_agent_settled(&self) {
        let Some(run) = self.lock().run.clone() else {
            return;
        };
        if (self.get_mode)() == CacheWarmingMode::Streaming {
            self.stop("agent run settled", None);
            return;
        }
        let mut run = run;
        run.phase = CacheWarmingPhase::Idle;
        if let Some(current) = self.lock().run.as_mut() {
            if current.generation == run.generation {
                current.phase = CacheWarmingPhase::Idle;
            }
        }
        let deadline = run.started_at + CACHE_WARMING_MAX_IDLE_AGE_MS;
        if run.next_warm_at > deadline || self.now_ms() >= deadline {
            self.stop("30-minute idle safety limit reached", None);
        }
    }

    /// [`CacheWarmer::on_mode_changed`].
    fn on_mode_changed(&self) {
        let Some(run) = self.lock().run.clone() else {
            return;
        };
        if let Some(reason) = self.mode_stop_reason(&run) {
            self.stop(&reason, None);
        }
    }

    /// Why the persisted mode forbids continuing this run, `getModeStopReason`.
    fn mode_stop_reason(&self, run: &ActiveRun) -> Option<String> {
        match ((self.get_mode)(), run.phase) {
            (CacheWarmingMode::Off, _) => Some("cache warming disabled".to_owned()),
            (CacheWarmingMode::Streaming, CacheWarmingPhase::Idle) => {
                Some("agent run settled".to_owned())
            }
            _ => None,
        }
    }

    /// Cancels the armed timer and the refresh's signal, `clearRun`.
    fn clear_run(&self) {
        let Some(run) = self.lock().run.take() else {
            return;
        };
        if let Some(timer) = &run.timer {
            timer.clear();
        }
        run.cancel.cancel();
    }

    /// Disarms any run and records why, `stop`.
    ///
    /// `stopped` carries the decision and the override flag of a run that ended on a decision, so
    /// `/session` can render what pi (or an extension) decided.
    fn stop(&self, reason: &str, stopped: Option<&CacheWarmingStatus>) {
        self.clear_run();
        let mut status = CacheWarmingStatus::stopped(reason);
        if let Some(stopped) = stopped {
            status.decision = stopped.decision;
            status.extension_override = stopped.extension_override;
        }
        self.lock().inactive = status;
    }

    /// Arms the refresh at `run.next_warm_at`, `schedule`.
    fn schedule(&self, mut run: ActiveRun) {
        run.extension_override = false;
        let now = self.now_ms();
        run.next_warm_at = now + run.delay_ms;
        // A timer can run late after sleep or event-loop blockage. Keep half of the planned
        // pre-expiry margin for that delay and request dispatch; a late refresh is likely a
        // full-price cache write, not a cache warm.
        run.refresh_deadline_at = run.next_warm_at + ((run.ttl_ms - run.delay_ms) / 2.0).floor();
        let deadline = run.started_at
            + match run.phase {
                CacheWarmingPhase::Idle => CACHE_WARMING_MAX_IDLE_AGE_MS,
                CacheWarmingPhase::Streaming => CACHE_WARMING_MAX_AGE_MS,
            };
        if run.next_warm_at > deadline || self.now_ms() >= deadline {
            let reason = match run.phase {
                CacheWarmingPhase::Idle => "30-minute idle safety limit reached",
                CacheWarmingPhase::Streaming => "one-hour safety limit reached",
            };
            self.stop(reason, None);
            return;
        }
        let remaining = run.next_warm_at - self.now_ms();
        let delay = if remaining > 0.0 { remaining } else { 0.0 };
        let generation = run.generation;
        let weak = self.self_weak.clone();
        let callback: Arc<dyn Fn() -> CacheWarmerFuture + Send + Sync> =
            Arc::new(move || -> CacheWarmerFuture {
                let weak = weak.clone();
                Box::pin(async move {
                    if let Some(inner) = weak.upgrade() {
                        inner.refresh(generation).await;
                    }
                })
            });
        let timer = self.scheduler.schedule(delay, callback);
        // The timer is armed while the run is installed, as the original assigns `run.timer` on the
        // live object. A replaced run gets cleared immediately: its refresh would warm nothing.
        let mut state = self.lock();
        match state.run.as_mut() {
            Some(current) if current.generation == run.generation && current.timer.is_none() => {
                run.timer = Some(timer);
                *current = run;
            }
            _ => timer.clear(),
        }
    }

    /// One refresh, `refresh`.
    async fn refresh(&self, generation: u64) {
        // The timer that fired this callback is spent; `timer: None` is what marks a refresh in
        // flight for `status`.
        let Some(run) = self.current_run(generation) else {
            return;
        };
        {
            let mut state = self.lock();
            if let Some(current) = state.run.as_mut() {
                if current.generation == generation {
                    current.timer = None;
                }
            }
        }
        if !self.validate_run(generation) {
            return;
        }
        if self.refresh_deadline_missed(generation) {
            return;
        }
        let decision = self.evaluate(&run);
        let mut action = decision.action;
        let event = CacheWarmingDecisionEvent {
            warm_cost: decision.warm_cost,
            miss_cost: decision.miss_cost,
            continuation_probability: decision.continuation_probability,
            action,
        };
        let decide = self.decide.clone();
        if let Ok(answer) = decide(event).await {
            action = answer;
        }
        if !self.validate_run(generation) || self.refresh_deadline_missed(generation) {
            return;
        }
        let extension_override = action != decision.action;
        if action == CacheWarmingAction::Stop {
            let reason = if extension_override {
                "stopped by extension"
            } else if decision.economics_available {
                "expected savings below threshold"
            } else {
                "cache economics unavailable"
            };
            self.stop(
                reason,
                Some(&CacheWarmingStatus {
                    state: CacheWarmingState::Inactive,
                    reason: Some(reason.to_owned()),
                    next_warm_at: None,
                    decision: Some(decision),
                    extension_override,
                }),
            );
            return;
        }

        if let Some(current) = self.lock().run.as_mut() {
            if current.generation == generation {
                current.extension_override = extension_override;
            }
        }
        let refresh = get_cache_warming_request_options(
            &run.request.options,
            &run.request.hooks,
            run.cancel.clone(),
        );
        let outcome = self
            .models
            .stream_simple(
                &run.request.model,
                &run.request.context,
                &refresh.options,
                &refresh.hooks,
            )
            .await;
        if !self.validate_run(generation) {
            return;
        }
        if let Ok(message) = outcome {
            if message.stop_reason != StopReason::Error
                && message.stop_reason != StopReason::Aborted
            {
                let note = if extension_override {
                    Some("extension override")
                } else {
                    None
                };
                let model = message
                    .response_model
                    .clone()
                    .unwrap_or_else(|| message.model.clone());
                let entry = self.session.append_usage(
                    "cache_warm",
                    message.provider.as_str(),
                    &model,
                    &message.usage,
                    note,
                );
                let on_warmed = self.lock().on_warmed.clone();
                if let Some(callback) = on_warmed {
                    callback(&entry);
                }
            }
        }
        // Cache warming is best effort and must not affect the active agent run.
        let still_armed = self
            .lock()
            .run
            .as_ref()
            .is_some_and(|current| current.generation == generation);
        if still_armed {
            self.schedule(run);
        }
    }

    /// The armed run with this generation, cloned so no lock is held across an await.
    fn current_run(&self, generation: u64) -> Option<ActiveRun> {
        self.lock()
            .run
            .as_ref()
            .filter(|run| run.generation == generation)
            .cloned()
    }

    /// Whether a refresh has run past its deadline, `refreshDeadlineMissed`.
    fn refresh_deadline_missed(&self, generation: u64) -> bool {
        let Some(run) = self.current_run(generation) else {
            return false;
        };
        if self.now_ms() <= run.refresh_deadline_at {
            return false;
        }
        self.stop("cache refresh deadline missed", None);
        true
    }

    /// Whether the run may still act, `validateRun`.
    fn validate_run(&self, generation: u64) -> bool {
        let Some(run) = self.current_run(generation) else {
            return false;
        };
        let reason = match self.mode_stop_reason(&run) {
            Some(reason) => Some(reason),
            None => {
                if (run.is_current)() {
                    None
                } else {
                    Some("conversation context changed".to_owned())
                }
            }
        };
        let Some(reason) = reason else {
            return true;
        };
        self.stop(&reason, None);
        false
    }

    /// `evaluateCacheWarming` for a run: the model, the branch's last prompt size, the phase.
    fn evaluate(&self, run: &ActiveRun) -> CacheWarmingDecision {
        evaluate_cache_warming(
            &run.request.model,
            last_prompt_tokens(&self.session.branch()),
            run.phase,
        )
    }
}

impl crate::core::agent_session::seams::CacheWarmer for CacheWarmer {
    fn start(&self, request: CacheWarmRequest, is_current: Arc<dyn Fn() -> bool + Send + Sync>) {
        CacheWarmer::start(self, request, is_current);
    }

    fn status(&self) -> Option<CacheWarmingStatus> {
        Some(CacheWarmer::status(self))
    }

    fn cancel(&self) {
        CacheWarmer::cancel(self);
    }

    fn is_warming(&self) -> bool {
        CacheWarmer::is_warming(self)
    }

    fn on_agent_settled(&self) {
        CacheWarmer::on_agent_settled(self);
    }

    fn on_mode_changed(&self) {
        CacheWarmer::on_mode_changed(self);
    }

    fn set_on_warmed(&self, callback: Option<crate::core::agent_session::seams::WarmedCallback>) {
        // The seam reports an entry id; the warmer's own callback carries the entry, which a caller
        // that wants the cost or the note needs. An adapter is the one line between them.
        let callback: Option<WarmedCallback> = callback.map(|callback| -> WarmedCallback {
            Arc::new(move |entry: &WarmUsageEntry| callback(entry.id.clone()))
        });
        CacheWarmer::set_on_warmed(self, callback);
    }
}

/// Prompt size of the most recent real request on the branch, `lastPromptTokens`.
///
/// Only an assistant message counts: a usage entry records a refresh, not the request whose cache is
/// being kept, and a compaction or a summary is not a prompt the provider charged for.
fn last_prompt_tokens(entries: &[SessionEntry]) -> f64 {
    for entry in entries.iter().rev() {
        if let SessionEntry::Message {
            message: pi_agent::AgentMessage::Llm(pi_ai_core::Message::Assistant(assistant)),
            ..
        } = entry
        {
            let usage = &assistant.usage;
            return usage.input.get() + usage.cache_read.get() + usage.cache_write.get();
        }
    }
    0.0
}

/// `formatDollars`: three decimals, with the sign outside the `$` as the original writes it.
#[must_use]
pub fn format_dollars(value: f64) -> String {
    if value < 0.0 {
        format!("-${}", js_to_fixed(value.abs(), 3))
    } else {
        format!("${}", js_to_fixed(value, 3))
    }
}

/// `formatCacheWarmingEconomics`: the continuation estimate and the threshold it is compared with.
#[must_use]
pub fn format_cache_warming_economics(decision: &CacheWarmingDecision) -> String {
    if !decision.economics_available {
        return "cache economics unavailable".to_owned();
    }
    let probability = js_round(decision.continuation_probability * 100.0);
    let probability_text = match decision.phase {
        CacheWarmingPhase::Streaming => {
            format!("{probability}% continuation probability while agent is running")
        }
        CacheWarmingPhase::Idle => format!("{probability}% continuation probability"),
    };
    let comparison = if decision.action == CacheWarmingAction::Warm {
        ">="
    } else {
        "<"
    };
    format!(
        "{probability_text}, expected savings {} {comparison} ${}",
        format_dollars(decision.expected_savings),
        js_to_fixed(CACHE_WARMING_MINIMUM_EXPECTED_SAVINGS, 3)
    )
}

/// `formatCacheWarmingDecisionTime`: the countdown, to the second, to the next refresh.
#[must_use]
pub fn format_cache_warming_decision_time(next_warm_at: Option<f64>, now: f64) -> String {
    let Some(next_warm_at) = next_warm_at else {
        return "Decision now".to_owned();
    };
    if next_warm_at <= now {
        return "Decision now".to_owned();
    }
    let remaining = ((next_warm_at - now) / 1000.0).ceil();
    let remaining = if remaining.is_finite() && remaining > 0.0 {
        remaining as i64
    } else {
        0
    };
    let hours = remaining / 3600;
    let minutes = (remaining % 3600) / 60;
    let seconds = remaining % 60;
    let mut parts: Vec<String> = Vec::new();
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if seconds > 0 || parts.is_empty() {
        parts.push(format!("{seconds}s"));
    }
    format!("Decision in {}", parts.join(" "))
}

/// One-line status for `/session`, `formatCacheWarmingStatus`.
#[must_use]
pub fn format_cache_warming_status(status: &CacheWarmingStatus, now: f64) -> String {
    // A decision is attached once pi (or an extension) acted on it; "inactive" without one never got
    // that far.
    let Some(decision) = status.decision.as_ref() else {
        return format!(
            "Inactive ({})",
            status.reason.as_deref().unwrap_or("unknown reason")
        );
    };
    if status.state == CacheWarmingState::Inactive
        && !decision.economics_available
        && !status.extension_override
    {
        return format!(
            "Inactive ({})",
            status.reason.as_deref().unwrap_or("unknown reason")
        );
    }
    let details = if status.extension_override {
        format!(
            "extension override, {}",
            format_cache_warming_economics(decision)
        )
    } else {
        format!(
            "{} -> {}",
            format_cache_warming_economics(decision),
            decision.action.as_str()
        )
    };
    match status.state {
        CacheWarmingState::Inactive => format!("Stopped ({details})"),
        CacheWarmingState::Refreshing => format!("Warming cache ({details})"),
        CacheWarmingState::Scheduled => format!(
            "{} ({details})",
            format_cache_warming_decision_time(status.next_warm_at, now)
        ),
    }
}

/// One-line transcript text for the total cost of one or more consecutive cache warms,
/// `formatCacheWarmingUsage`.
#[must_use]
pub fn format_cache_warming_usage(total_cost: f64, note: Option<&str>) -> String {
    // `note ? ... : ""`: an empty note is falsy in the original, so it adds nothing.
    let note_text = note
        .filter(|note| !note.is_empty())
        .map(|note| format!(" ({note})"))
        .unwrap_or_default();
    let fixed = js_to_fixed(total_cost, 6);
    format!("Cache warmed{note_text}: ${}", trim_trailing_zeros(&fixed))
}

/// `text.replace(/(\.\d{3}\d*?)0+$/, "$1")`: keep at least three decimals and drop the zeros after.
///
/// `toFixed(6)` always writes exactly six, so the rule only ever shortens the tail.
fn trim_trailing_zeros(text: &str) -> String {
    let Some(dot) = text.rfind('.') else {
        return text.to_owned();
    };
    let decimals = &text[dot + 1..];
    if decimals.len() <= 3 || !decimals.chars().all(|c| c.is_ascii_digit()) {
        return text.to_owned();
    }
    let kept = decimals.trim_end_matches('0');
    // The regex keeps the first three decimals whatever follows them, so an all-zero tail is
    // shortened to `"000"` rather than dropped.
    let kept = if kept.len() <= 3 {
        &decimals[..3]
    } else {
        kept
    };
    format!("{}.{kept}", &text[..dot])
}

/// `Math.round`: a halfway case rounds towards positive infinity, unlike `f64::round`.
fn js_round(value: f64) -> i64 {
    if !value.is_finite() {
        return 0;
    }
    (value + 0.5).floor() as i64
}

/// `Number.prototype.toFixed`, from the one implementation the workspace already carries.
fn js_to_fixed(value: f64, digits: usize) -> String {
    pi_mcp::js_number::to_fixed(value, digits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dollars_keep_the_sign_outside_the_symbol() {
        assert_eq!(format_dollars(0.36), "$0.360");
        assert_eq!(format_dollars(-0.004), "-$0.004");
        assert_eq!(format_dollars(0.0), "$0.000");
        // `-0` is not less than zero, and `(-0).toFixed(3)` is `"0.000"`.
        assert_eq!(format_dollars(-0.0), "$0.000");
    }

    #[test]
    fn usage_keeps_at_least_three_decimals() {
        assert_eq!(
            format_cache_warming_usage(0.029_497_25, Some("extension override")),
            "Cache warmed (extension override): $0.029497"
        );
        assert_eq!(
            format_cache_warming_usage(0.03, None),
            "Cache warmed: $0.030"
        );
        assert_eq!(
            format_cache_warming_usage(0.0, None),
            "Cache warmed: $0.000"
        );
    }

    #[test]
    fn the_countdown_omits_zero_parts() {
        assert_eq!(
            format_cache_warming_decision_time(Some(222_000.0), 0.0),
            "Decision in 3m 42s"
        );
        assert_eq!(
            format_cache_warming_decision_time(Some(3_600_000.0), 0.0),
            "Decision in 1h"
        );
        assert_eq!(
            format_cache_warming_decision_time(Some(90_000.0), 0.0),
            "Decision in 1m 30s"
        );
        assert_eq!(
            format_cache_warming_decision_time(Some(0.0), 0.0),
            "Decision now"
        );
        assert_eq!(
            format_cache_warming_decision_time(None, 0.0),
            "Decision now"
        );
    }

    #[test]
    fn a_mode_round_trips_through_its_wire_name() {
        for mode in CACHE_WARMING_MODES {
            assert_eq!(CacheWarmingMode::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(CacheWarmingMode::parse("sometimes"), None);
        assert_eq!(
            CacheWarmingMode::from_setting(Some("streaming")),
            CacheWarmingMode::Streaming
        );
        assert_eq!(
            CacheWarmingMode::from_setting(Some("sometimes")),
            CacheWarmingMode::Idle
        );
        assert_eq!(CacheWarmingMode::from_setting(None), CacheWarmingMode::Idle);
    }
}
