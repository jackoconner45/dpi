// `/tree`: open the session tree selector, `showTreeSelector`'s entry.
//
// An empty session has nothing to navigate, so the command answers with a status line instead of an
// empty selector - the original checks the same thing before mounting the component.

use crate::core::agent_session::AgentSession;

use super::context::{CommandSink, Dispatch, HostAction, Selector};

/// The status shown for a session with no entries.
pub const NO_ENTRIES: &str = "No entries in session";

/// Runs `/tree`.
pub fn handle(session: &AgentSession, sink: &dyn CommandSink) -> Dispatch {
    if session.store().entries().is_empty() {
        sink.status(NO_ENTRIES);
        return Dispatch::Done;
    }
    Dispatch::Host(HostAction::Open(Selector::Tree))
}
