// The failures the original throws.
//
// Everything a *model* or *provider* does wrong arrives as an event, not as an `Err`: a failed
// request is an `error` assistant message, and a failed tool is an error tool result. What is left
// here is the small set of caller mistakes and transport-contract violations the original raises as
// exceptions, plus one case where the original would hang.
//
// The `Display` text is the original's `error.message` byte for byte, because callers match on it
// (the coding agent checks "already processing" to decide whether to queue) and because it is what a
// user sees in a session log.

use std::fmt;

/// A failure of the agent API rather than of a model, a provider or a tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentError {
    /// No stream function was passed and no default is installed.
    NoDefaultStreamFn,
    /// An assistant stream ended without a `done` or `error` event.
    ///
    /// The original awaits a promise nothing will resolve and hangs; a Rust future cannot hang by
    /// accident, so this is reported instead. See [`crate::run_agent_loop`].
    StreamEndedWithoutResult,
    /// `continue` was asked for with an empty transcript.
    EmptyContextForContinue,
    /// `continue` was asked for and the last message is an assistant message.
    ContinueFromAssistant,
    /// `prompt` was called while a run is in flight.
    PromptWhileStreaming,
    /// `continue` was called while a run is in flight.
    ContinueWhileStreaming,
    /// `reset` was called while a run is in flight.
    ResetWhileStreaming,
    /// A run was started while another is in flight.
    RunWhileActive,
    /// `continue` was asked for and there is nothing to continue from.
    NothingToContinue,
    /// An event listener was invoked while no run is active.
    ListenerOutsideRun,
}

impl fmt::Display for AgentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NoDefaultStreamFn => {
                "No default stream function configured. Pass streamFn explicitly or call setDefaultStreamFn()."
            }
            Self::StreamEndedWithoutResult => {
                "the assistant message stream ended without a done or error event"
            }
            Self::EmptyContextForContinue => "Cannot continue: no messages in context",
            Self::ContinueFromAssistant => "Cannot continue from message role: assistant",
            Self::PromptWhileStreaming => {
                "Agent is already processing a prompt. Use steer() or followUp() to queue messages, or wait for completion."
            }
            Self::ContinueWhileStreaming => {
                "Agent is already processing. Wait for completion before continuing."
            }
            Self::ResetWhileStreaming => {
                "Agent is already processing. Wait for completion before resetting."
            }
            Self::RunWhileActive => "Agent is already processing.",
            Self::NothingToContinue => "No messages to continue from",
            Self::ListenerOutsideRun => "Agent listener invoked outside active run",
        })
    }
}

impl std::error::Error for AgentError {}
