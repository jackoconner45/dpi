// `/clone`: duplicate the session at its current position, `handleCloneCommand`.
//
// Cloning before anything was said would duplicate nothing, so an empty leaf is a status line rather
// than a fork of the root.

use crate::core::agent_session::AgentSession;

use super::context::{CommandSink, Dispatch, HostAction};

/// The status shown when the session has no leaf to clone.
pub const NOTHING: &str = "Nothing to clone yet";

/// The status shown after the clone was created.
pub const CLONED: &str = "Cloned to new session";

/// Runs `/clone`.
pub fn handle(session: &AgentSession, sink: &dyn CommandSink) -> Dispatch {
    if session.store().leaf_id().is_none() {
        sink.status(NOTHING);
        return Dispatch::Done;
    }
    Dispatch::Host(HostAction::Clone)
}
