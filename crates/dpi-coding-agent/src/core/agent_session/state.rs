// The session's own state: what phase it is in, and the bookkeeping each phase needs.
//
// The original keeps roughly forty fields on the class. Ported literally, those become forty booleans
// and option fields whose valid combinations nobody can name - `isStreaming` and `isCompacting` are
// mutually exclusive in some paths and not others, and `agentRunAbortRequested` only means something
// while a run exists. So the phase is a tagged union ([`Activity`]) and the fields that outlive a
// phase are grouped by what they belong to.
//
// ## The phases
//
//   * **Idle** - nothing running. A prompt may start a run.
//   * **Running** - a run exists; `agent.prompt()` or `agent.continue()` is in flight.
//     `abort_requested` is only meaningful here, which is why it lives in this variant rather than
//     beside it: there is no way to observe "abort requested but no run".
//   * **Retrying** - a run exists and the loop is sleeping before another request. Separate from
//     `Running` because `abort` cancels the sleep rather than the run, and because a UI shows a
//     countdown that a plain run does not have.
//
// Compaction and branch summarization are *not* phases: they run beside a run (a threshold compaction
// happens between two requests, a manual one after an abort) and their cancellation handles are live
// only while the summarization call is. They are fields in [`Maintenance`], and `is_compacting` is
// derived from them - three "is something compacting" booleans collapsed into one question with three
// answers to check.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use dpi_ai_core::{AssistantMessage, CancelToken};
use tokio::sync::Notify;

use crate::messages::CustomMessage;

/// What the session is doing right now.
#[derive(Debug, Default)]
pub enum Activity {
    /// Nothing is running.
    #[default]
    Idle,
    /// A run is in flight.
    Running {
        /// Whether an abort was requested before the run could be cancelled directly.
        ///
        /// A `prompt()` still preparing its messages has no agent run to abort, so it records the
        /// request here and the run is cancelled as soon as it exists. That is the original's
        /// `_agentRunAbortRequested`.
        abort_requested: AtomicBool,
    },
    /// A run is in flight and the loop is sleeping before another request.
    Retrying {
        /// The backoff's cancellation handle, so `abort` interrupts the sleep.
        sleep: CancelToken,
        /// Whether an abort was requested.
        abort_requested: AtomicBool,
    },
}

impl Activity {
    /// Whether a run exists, in either of its two forms.
    #[must_use]
    pub fn has_run(&self) -> bool {
        !matches!(self, Activity::Idle)
    }

    /// Whether an abort was requested for the run that exists.
    #[must_use]
    pub fn abort_requested(&self) -> bool {
        match self {
            Activity::Idle => false,
            Activity::Running { abort_requested }
            | Activity::Retrying {
                abort_requested, ..
            } => abort_requested.load(Ordering::SeqCst),
        }
    }
}

/// Whether a compaction or a branch summary is running, and how to cancel it.
///
/// Three handles because the original cancels them separately: a manual compaction and an automatic one
/// can both be running for an instant, and tree navigation is neither. One field per trigger means
/// `abort_compaction` cannot cancel a branch summary by mistake.
#[derive(Debug, Default)]
pub struct Maintenance {
    /// The manual compaction's handle.
    pub manual: Option<CancelToken>,
    /// The automatic compaction's handle.
    pub automatic: Option<CancelToken>,
    /// The branch summary's handle.
    pub branch_summary: Option<CancelToken>,
}

impl Maintenance {
    /// Whether anything is compacting.
    #[must_use]
    pub fn is_compacting(&self) -> bool {
        self.manual.is_some() || self.automatic.is_some() || self.branch_summary.is_some()
    }
}

/// The messages queued behind the running turn, and the ones meant for the next prompt.
///
/// The text lists exist for the UI: the agent's own queues hold the messages, and a UI needs the text to
/// show a pending count and to restore the editor when the user aborts. They are removed when the
/// message is delivered, which is why the session watches `message_start` for a user message.
#[derive(Debug, Default)]
pub struct Queues {
    /// Steering texts that have not been delivered.
    pub steering: Vec<String>,
    /// Follow-up texts that have not been delivered.
    pub follow_up: Vec<String>,
    /// Messages queued for the next prompt ("asides").
    pub pending_next_turn: Vec<CustomMessage>,
    /// Context-only custom messages queued during a run.
    ///
    /// Appending one immediately would put it between an assistant's tool call and its result, which a
    /// provider validating message order rejects on replay. They are flushed after the turn's tool
    /// results are in.
    pub pending_custom: Vec<CustomMessage>,
    /// Bash results recorded while the agent was streaming, for the same reason.
    pub pending_bash: Vec<crate::messages::BashExecutionMessage>,
}

impl Queues {
    /// How many user messages are waiting.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.steering.len() + self.follow_up.len()
    }

    /// Removes the first queued text matching `text`, preferring the steering queue.
    ///
    /// Preferring steering is the original's order, and it matters: the same text may sit in both
    /// queues, and the one delivered is the one the loop drained first.
    pub fn take_delivered(&mut self, text: &str) -> Option<QueueKind> {
        if let Some(index) = self.steering.iter().position(|queued| queued == text) {
            self.steering.remove(index);
            return Some(QueueKind::Steering);
        }
        let index = self.follow_up.iter().position(|queued| queued == text)?;
        self.follow_up.remove(index);
        Some(QueueKind::FollowUp)
    }
}

/// Which queue a delivered message came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueKind {
    /// The steering queue.
    Steering,
    /// The follow-up queue.
    FollowUp,
}

/// The idle wait: a caller asking to wait for idle joins a notification the settling run completes.
///
/// A [`Notify`] plus a flag, and not a oneshot channel: the wait is created before the waiter arrives and
/// resolved after, which a oneshot cannot do without storing its sender.
#[derive(Debug, Default)]
pub struct IdleWait {
    notify: Notify,
    waiting: AtomicBool,
}

impl IdleWait {
    /// A wait nobody has joined.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks a waiter present, so a later resolve wakes it.
    pub fn register(&self) {
        self.waiting.store(true, Ordering::SeqCst);
    }

    /// Wakes a registered waiter, if there is one. Idempotent.
    pub fn resolve(&self) {
        if self.waiting.swap(false, Ordering::SeqCst) {
            self.notify.notify_waiters();
        }
    }

    /// Whether somebody is waiting.
    #[must_use]
    pub fn is_waited(&self) -> bool {
        self.waiting.load(Ordering::SeqCst)
    }

    /// Waits until [`IdleWait::resolve`] is called.
    pub async fn wait(&self) {
        self.notify.notified().await;
    }
}

/// The session's mutable state, behind one lock.
///
/// One lock rather than one per group: every mutation happens between awaits in the session's own
/// methods, and splitting the lock would let a reader observe a phase change without the bookkeeping
/// that accompanies it (`Running` without the abort flag, `Idle` while a compaction handle is live). The
/// guarded work is short field assignment, never a lock held across an await.
#[derive(Debug)]
pub struct SessionState {
    /// What the session is doing.
    pub activity: Activity,
    /// Compaction and summarization handles.
    pub maintenance: Maintenance,
    /// The queued messages.
    pub queues: Queues,
    /// The failed response the next request repeats, `_failedResponse`.
    pub failed_response: Option<AssistantMessage>,
    /// How many retry attempts have been made since the last success.
    pub retry_attempt: u32,
    /// Whether an overflow recovery was already attempted for this run.
    ///
    /// Recovery is tried once per run: a second overflow after a compaction-and-retry is reported as a
    /// failure with an explanation, because compacting again would summarize a summary.
    pub overflow_recovery_attempted: bool,
    /// How many prompts are between their input hooks and their run.
    ///
    /// Tree navigation refuses while this is non-zero: a prompt whose context is not yet reserved could
    /// otherwise start after navigation moved the leaf.
    pub prompt_preflight: usize,
    /// Whether the session is emitting `agent_settled`.
    ///
    /// A handler that prompts from `agent_settled` cannot start a run (the run is finishing), so its
    /// prompt is deferred and runs once settling completes.
    pub settling: bool,
    /// Actions deferred until settling completes, in arrival order.
    pub deferred_settled: Vec<DeferredAction>,
    /// Whether the last turn was inside `agent_before_settle`.
    pub is_before_settle: bool,
    /// Whether an abort arrived during `agent_before_settle`.
    pub abort_during_before_settle: bool,
    /// The turn index, which `turn_start` and `turn_end` report.
    pub turn_index: u64,
    /// The last assistant message of the run in flight, which post-run handling reads.
    pub last_assistant: Option<AssistantMessage>,
    /// How the last turn ended, which a boundary handler is told.
    ///
    /// Initialised to `Completed`, which is what a session that never ran a turn reports.
    pub last_outcome: crate::extensions::event::AgentActivityOutcome,
    /// The prompt options the running turn uses, when a `before_agent_start` handler changed them.
    pub run_prompt_options: Option<crate::core::agent_session::config::PromptOptionsState>,
    /// The prompt options with no run in flight.
    pub base_prompt_options: crate::core::agent_session::config::PromptOptionsState,
    /// The run's abort handle, which a nested tool call's pipeline shares.
    pub run_signal: Option<CancelToken>,
    /// The bash commands in flight, so `abort_bash` can cancel each.
    pub bash_aborts: Vec<CancelToken>,
    /// Tool names a restored loadout names that are not registered yet.
    ///
    /// Tools of MCP servers still connecting. They are activated when they register, and dropped when a
    /// loadout deactivates a tool of that restored set or the next agent run starts.
    pub pending_tool_names: std::collections::BTreeSet<String>,
    /// The restored or reloaded loadout `pending_tool_names` belongs to.
    pub restored_tool_names: std::collections::BTreeSet<String>,
    /// The message each transcript position came from, by index.
    ///
    /// The original uses a `WeakMap` keyed by message identity; a Rust transcript is a `Vec` of values and
    /// identity is not observable, so the id travels beside the message. Shorter than the transcript when
    /// the tail has no entry yet.
    pub entry_ids: Vec<Option<String>>,
    /// Extension events a synchronous setter produced, which the next turn dispatches.
    ///
    /// The original fires `thinking_level_select` and `session_info_changed` with `void emit(...)`, so the
    /// handler runs after the setter returns. A Rust setter cannot await, so the event is recorded here and
    /// the run's `agent_start` drains it; a session with no run drains it on the next prompt.
    pub pending_extension_events: Vec<crate::extensions::ExtensionEvent>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            activity: Activity::default(),
            maintenance: Maintenance::default(),
            queues: Queues::default(),
            failed_response: None,
            retry_attempt: 0,
            overflow_recovery_attempted: false,
            prompt_preflight: 0,
            settling: false,
            deferred_settled: Vec::new(),
            is_before_settle: false,
            abort_during_before_settle: false,
            turn_index: 0,
            last_assistant: None,
            last_outcome: crate::extensions::event::AgentActivityOutcome::Completed,
            run_prompt_options: None,
            base_prompt_options: Default::default(),
            run_signal: None,
            bash_aborts: Vec::new(),
            pending_tool_names: Default::default(),
            restored_tool_names: Default::default(),
            entry_ids: Vec::new(),
            pending_extension_events: Vec::new(),
        }
    }
}

impl SessionState {
    /// Whether a run exists.
    #[must_use]
    pub fn has_run(&self) -> bool {
        self.activity.has_run()
    }

    /// Marks the session idle, clearing the run's abort handle.
    pub fn go_idle(&mut self) {
        self.activity = Activity::Idle;
        self.run_signal = None;
    }

    /// Starts a run, clearing any earlier abort request.
    pub fn start_run(&mut self, signal: CancelToken) {
        self.activity = Activity::Running {
            abort_requested: AtomicBool::new(false),
        };
        self.run_signal = Some(signal);
    }

    /// Records that the loop is sleeping before another attempt.
    pub fn start_retry_sleep(&mut self, sleep: CancelToken) {
        let abort_requested = self.activity.abort_requested();
        self.activity = Activity::Retrying {
            sleep,
            abort_requested: AtomicBool::new(abort_requested),
        };
    }

    /// Records that the sleep ended and the run is active again.
    pub fn end_retry_sleep(&mut self) {
        if let Activity::Retrying {
            abort_requested, ..
        } = &self.activity
        {
            self.activity = Activity::Running {
                abort_requested: AtomicBool::new(abort_requested.load(Ordering::SeqCst)),
            };
        }
    }

    /// Requests cancellation of the run in flight, if there is one.
    ///
    /// Returns whether a run was there to ask, which is what the original's
    /// `if (this._isAgentRunActive)` decides: an abort that finds nothing has no effect.
    pub fn request_abort(&mut self) -> bool {
        match &self.activity {
            Activity::Idle => false,
            Activity::Running { abort_requested }
            | Activity::Retrying {
                abort_requested, ..
            } => {
                abort_requested.store(true, Ordering::SeqCst);
                true
            }
        }
    }

    /// Whether an abort was requested for the run in flight.
    #[must_use]
    pub fn abort_requested(&self) -> bool {
        self.activity.abort_requested()
    }
}

/// A prompt or a custom message deferred until settling completes.
///
/// The original stores `() => Promise<void>` closures. The two deferred actions are known, so they are a
/// tagged value: the same two entry points in the same order, with no closure allocation and no risk of a
/// captured `&self` outliving the call.
#[derive(Clone, Debug)]
pub enum DeferredAction {
    /// Re-run `prompt` with these arguments once settling completes.
    Prompt {
        /// The prompt text.
        text: String,
        /// Its options.
        options: crate::core::agent_session::config::PromptOptions,
    },
    /// Re-run `send_custom_message` once settling completes.
    CustomMessage {
        /// The message.
        message: CustomMessage,
        /// Whether to trigger a turn.
        trigger_turn: bool,
        /// The delivery mode, when it was given.
        deliver_as: Option<Delivery>,
    },
}

/// How a custom message is delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Interrupt the running turn after its tool calls.
    Steer,
    /// Wait until the agent would stop.
    FollowUp,
    /// Carry it with the next user prompt.
    NextTurn,
}

impl Delivery {
    /// The wire spelling, which is also the original's option value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Delivery::Steer => "steer",
            Delivery::FollowUp => "followUp",
            Delivery::NextTurn => "nextTurn",
        }
    }

    /// The streaming behaviour this delivery maps to, when it queues behind a run.
    #[must_use]
    pub fn streaming_behavior(
        self,
    ) -> Option<crate::core::agent_session::config::StreamingBehavior> {
        match self {
            Delivery::Steer => Some(crate::core::agent_session::config::StreamingBehavior::Steer),
            Delivery::FollowUp => {
                Some(crate::core::agent_session::config::StreamingBehavior::FollowUp)
            }
            Delivery::NextTurn => None,
        }
    }
}

/// The shared state the session's methods and its installed hooks both reach.
///
/// One `Arc` of this is what the agent's hooks capture, which is how a hook installed at construction sees
/// the state a later method changed. The original achieves the same with closures over `this`.
#[derive(Debug, Default)]
pub struct SharedState {
    /// The session state.
    pub state: Mutex<SessionState>,
    /// The idle wait.
    pub idle: Arc<IdleWait>,
}

impl SharedState {
    /// An empty shared state.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Runs `f` against the state.
    ///
    /// The lock is never held across an await, so a poisoned lock means a panic inside a short field
    /// update; recovering the guard is the honest answer, since the alternative is propagating a panic
    /// that has already unwound.
    pub fn with<R>(&self, f: impl FnOnce(&mut SessionState) -> R) -> R {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_can_be_aborted_only_while_it_exists() {
        let mut state = SessionState::default();
        assert!(!state.request_abort());
        assert!(!state.abort_requested());

        state.start_run(CancelToken::new());
        assert!(state.has_run());
        assert!(state.request_abort());
        assert!(state.abort_requested());

        state.go_idle();
        assert!(!state.has_run());
        assert!(!state.abort_requested());
    }

    #[test]
    fn a_new_run_forgets_the_previous_abort() {
        let mut state = SessionState::default();
        state.start_run(CancelToken::new());
        state.request_abort();
        state.start_run(CancelToken::new());
        assert!(!state.abort_requested());
    }

    #[test]
    fn a_retry_sleep_keeps_the_abort_request_and_returns_to_running() {
        let mut state = SessionState::default();
        state.start_run(CancelToken::new());
        state.request_abort();
        state.start_retry_sleep(CancelToken::new());
        assert!(state.has_run());
        assert!(state.abort_requested());
        state.end_retry_sleep();
        assert!(matches!(state.activity, Activity::Running { .. }));
        assert!(state.abort_requested());
    }

    #[test]
    fn the_steering_queue_is_checked_before_the_follow_up_one() {
        let mut queues = Queues {
            steering: vec!["same".to_owned(), "first".to_owned()],
            follow_up: vec!["same".to_owned()],
            ..Queues::default()
        };
        assert_eq!(queues.take_delivered("same"), Some(QueueKind::Steering));
        assert_eq!(queues.steering, vec!["first".to_owned()]);
        assert_eq!(queues.follow_up, vec!["same".to_owned()]);
        assert_eq!(queues.pending_count(), 2);
        assert_eq!(queues.take_delivered("missing"), None);
    }

    #[test]
    fn compacting_is_any_of_the_three_handles() {
        let mut maintenance = Maintenance::default();
        assert!(!maintenance.is_compacting());
        maintenance.branch_summary = Some(CancelToken::new());
        assert!(maintenance.is_compacting());
    }

    #[test]
    fn an_idle_wait_is_resolved_once() {
        let idle = IdleWait::new();
        idle.resolve();
        idle.register();
        assert!(idle.is_waited());
        idle.resolve();
        assert!(!idle.is_waited());
        // A second resolve has nothing to wake.
        idle.resolve();
        assert!(!idle.is_waited());
    }
}
