// `/fork`: start a new session before one of the user's messages, `showUserMessageSelector`'s entry.
//
// The selector is the host's; the empty case is not, because "there is nothing to fork from" is a fact
// about the transcript rather than about the UI.

use crate::core::agent_session::AgentSession;

use super::context::{CommandSink, Dispatch, HostAction, Selector};

/// The status shown when the session has no user message to fork from.
pub const NO_MESSAGES: &str = "No messages to fork from";

/// The status shown after a fork was created.
pub const FORKED: &str = "Forked to new session";

/// Runs `/fork`.
pub fn handle(session: &AgentSession, sink: &dyn CommandSink) -> Dispatch {
    if session.user_messages_for_forking().is_empty() {
        sink.status(NO_MESSAGES);
        return Dispatch::Done;
    }
    Dispatch::Host(HostAction::Open(Selector::Fork))
}
