// The events a session publishes, which is what every mode's I/O layer renders.
//
// `AgentSessionEvent` in the original is a union of three things: the agent's own `AgentEvent` (with
// `agent_end` replaced by one that reports `willRetry`), and a set of session-only events for
// queueing, compaction, retries, persistence and summarization. The agent's events are
// [`dpi_agent::AgentEvent`], so this enum carries them by value in [`AgentSessionEvent::Agent`]
// instead of restating eleven variants: a mode that already renders `AgentEvent` keeps one match arm.
//
// ## Why a tagged union and not a struct of optional fields
//
// A session is in one of several states at any moment - idle, streaming, compacting, aborting - and
// every transition publishes an event that names the state it entered and why. The original's union
// says that in the type; a struct of `Option`s would let a producer publish `compaction_end` with no
// `compaction_start`, which is exactly the bug a consumer's match arm exists to prevent.
//
// ## `parentToolCallId`
//
// A tool call that another tool made through `ctx.executeTool()` tags its own tool events with the
// caller's id, so a renderer can nest them. The original expresses that as a conditional intersection
// over three `AgentEvent` members; here the tag travels beside the agent event, in
// [`AgentSessionEvent::Agent`]'s `parent_tool_call_id`, because the same `AgentEvent` value is
// emitted whether or not a nested call produced it.

use dpi_agent::AgentEvent;
use dpi_ai_core::JsNumber;

use crate::core::agent_session::config::CompactionReason;

/// A replacement for `agent_end`, which reports whether a retry follows.
///
/// The original excludes `agent_end` from the union it reuses and declares its own with
/// `willRetry`, because a mode has to decide between showing "done" and "retrying" at the moment the
/// run ends. The message list is not repeated here: `agent_end`'s messages are the run's, and every
/// listener that needs them already saw `Agent::messages`. The original keeps them in the event, so
/// the port does too, and a listener written against dpi reads the same field.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentEndEvent {
    /// Every message this run produced, in order.
    pub messages: Vec<dpi_agent::AgentMessage>,
    /// Whether an automatic retry will follow, which decides what the UI shows.
    pub will_retry: bool,
}

/// Everything a session publishes.
///
/// One variant per member of the original's union, with `Agent` carrying the agent's eleven. A
/// listener that only cares about session-level bookkeeping matches `Agent { .. } => {}` and pays no
/// cost for the agent protocol.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum AgentSessionEvent {
    /// One of the agent loop's events, forwarded unchanged except for `agent_end`.
    Agent {
        /// The event as the loop emitted it.
        event: AgentEvent,
        /// The tool call that issued a nested call, when a tool made this one.
        parent_tool_call_id: Option<String>,
    },
    /// The run ended, and the session knows whether a retry follows.
    ///
    /// Separate from [`AgentSessionEvent::Agent`] because the loop's `agent_end` cannot know it: the
    /// decision is the session's, taken from the retry policy and the attempt counter.
    AgentEnd(AgentEndEvent),
    /// The run settled: no further work is scheduled and the session is idle.
    AgentSettled {
        /// Whether the run was cancelled.
        aborted: bool,
    },
    /// The pending queues changed.
    QueueUpdate {
        /// Steering messages that have not been delivered.
        steering: Vec<String>,
        /// Follow-up messages that have not been delivered.
        follow_up: Vec<String>,
    },
    /// Compaction started.
    CompactionStart {
        /// What triggered it.
        reason: CompactionReason,
    },
    /// A transcript entry was appended.
    ///
    /// The id is the entry's; the entry itself is the store's, which is why this carries the id and
    /// not the value. The original carries the entry object, and a mode reads its `id` and its kind;
    /// a host that wants the entry asks the store for it by id.
    EntryAppended {
        /// The appended entry's id.
        entry_id: String,
    },
    /// The session's display name changed.
    SessionInfoChanged {
        /// The new name, or `None` when it was cleared.
        name: Option<String>,
    },
    /// The thinking level changed.
    ThinkingLevelChanged {
        /// The effective level, after clamping.
        level: dpi_ai_core::ModelThinkingLevel,
    },
    /// Compaction finished, whether it produced a summary or failed.
    ///
    /// One variant for both outcomes because a mode's spinner has one stop; `result` is `None` when
    /// `error_message` is set or the compaction was aborted.
    CompactionEnd {
        /// What triggered it.
        reason: CompactionReason,
        /// The summary and its accounting, when compaction succeeded.
        result: Option<CompactionResult>,
        /// Whether it was cancelled.
        aborted: bool,
        /// Whether the interrupted turn will be retried.
        will_retry: bool,
        /// The failure a user reads, when it failed.
        error_message: Option<String>,
    },
    /// An automatic retry was scheduled.
    AutoRetryStart {
        /// The attempt number, one-based.
        attempt: u32,
        /// How many attempts the policy allows.
        max_attempts: u32,
        /// The backoff before the attempt.
        delay_ms: JsNumber,
        /// The error that caused the retry.
        error_message: String,
    },
    /// Automatic retrying ended, successfully or not.
    AutoRetryEnd {
        /// Whether a later attempt completed.
        success: bool,
        /// The last attempt number.
        attempt: u32,
        /// The final failure, when retrying gave up.
        final_error: Option<String>,
    },
    /// A summarization call scheduled a retry.
    SummarizationRetryScheduled {
        /// The attempt number, one-based.
        attempt: u32,
        /// How many attempts the policy allows.
        max_attempts: u32,
        /// The backoff before the attempt.
        delay_ms: JsNumber,
        /// The error that caused the retry.
        error_message: String,
    },
    /// A summarization retry began.
    SummarizationRetryAttemptStart {
        /// What is being summarized, and why for a compaction.
        source: SummarizationSource,
    },
    /// Summarization retrying finished.
    SummarizationRetryFinished,
    /// A bash command produced output while it ran.
    BashExecutionUpdate {
        /// The identifier the caller passed to `execute_bash`, for telling two runs apart.
        id: Option<String>,
        /// The chunk.
        delta: String,
    },
}

impl AgentSessionEvent {
    /// The event's wire name, which is the original's `type` member.
    ///
    /// The agent's own events keep their tags, so one name decides what a listener switches on. A
    /// nested call's tool event has the agent's tag; `parentToolCallId` is a payload, not a tag, in
    /// the original too.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            AgentSessionEvent::Agent { event, .. } => event.type_name(),
            AgentSessionEvent::AgentEnd(_) => "agent_end",
            AgentSessionEvent::AgentSettled { .. } => "agent_settled",
            AgentSessionEvent::QueueUpdate { .. } => "queue_update",
            AgentSessionEvent::CompactionStart { .. } => "compaction_start",
            AgentSessionEvent::EntryAppended { .. } => "entry_appended",
            AgentSessionEvent::SessionInfoChanged { .. } => "session_info_changed",
            AgentSessionEvent::ThinkingLevelChanged { .. } => "thinking_level_changed",
            AgentSessionEvent::CompactionEnd { .. } => "compaction_end",
            AgentSessionEvent::AutoRetryStart { .. } => "auto_retry_start",
            AgentSessionEvent::AutoRetryEnd { .. } => "auto_retry_end",
            AgentSessionEvent::SummarizationRetryScheduled { .. } => {
                "summarization_retry_scheduled"
            }
            AgentSessionEvent::SummarizationRetryAttemptStart { .. } => {
                "summarization_retry_attempt_start"
            }
            AgentSessionEvent::SummarizationRetryFinished => "summarization_retry_finished",
            AgentSessionEvent::BashExecutionUpdate { .. } => "bash_execution_update",
        }
    }
}

/// What a summarization retry is summarizing.
///
/// The original models this as a two-member union with a bare `reason` on the compaction arm, which
/// Rust cannot tag without the reason being present on both. A tagged enum keeps
/// `summarization_retry_attempt_start`'s payload exactly as dpi writes it: `source` alone, plus
/// `reason` only for compaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SummarizationSource {
    /// A branch summary for tree navigation.
    BranchSummary,
    /// A compaction, with what triggered it.
    Compaction(CompactionReason),
}

impl SummarizationSource {
    /// The `source` member's wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SummarizationSource::BranchSummary => "branchSummary",
            SummarizationSource::Compaction(_) => "compaction",
        }
    }
}

/// A compaction's result, as `compaction_end` and the manual entry point report it.
///
/// `estimated_tokens_after` is measured from the projection the compaction produced, so a caller
/// showing "before → after" reads two numbers computed the same way.
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionResult {
    /// The summary that replaced the history.
    pub summary: String,
    /// The first entry the summary did not replace.
    pub first_kept_entry_id: String,
    /// The context size before compaction.
    pub tokens_before: f64,
    /// The context size after it.
    pub estimated_tokens_after: f64,
    /// Usage from the summarizing request.
    pub usage: Option<dpi_ai_core::Usage>,
    /// Whatever the compiler attached for its own renderer.
    pub details: Option<dpi_ai_core::JsonValue>,
}
