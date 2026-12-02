// `/reload`: reload keybindings, extensions, skills, prompts, themes and context files, `handleReloadCommand`.
//
// The two guards come first and are messages of their own: reloading while a response streams would tear
// down the runtime the response is using, and while compaction runs it would replace the compaction's own
// session. The host performs the reload because it owns the theme registry and the extension runner.

use crate::core::agent_session::AgentSession;

use super::context::{CommandSink, Dispatch, HostAction};

/// The status shown after a successful reload.
pub const RELOADED: &str =
    "Reloaded keybindings, extensions, skills, prompts, themes, and context files";

/// The warning shown while a response is streaming.
pub const WAIT_FOR_RESPONSE: &str = "Wait for the current response to finish before reloading.";

/// The warning shown while compaction runs.
pub const WAIT_FOR_COMPACTION: &str = "Wait for compaction to finish before reloading.";

/// The error shown when the reload itself failed.
#[must_use]
pub fn failed(message: &str) -> String {
    format!("Reload failed: {message}")
}

/// Runs `/reload`.
pub fn handle(session: &AgentSession, sink: &dyn CommandSink) -> Dispatch {
    if session.is_streaming() {
        sink.warning(WAIT_FOR_RESPONSE);
        return Dispatch::Done;
    }
    if session.is_compacting() {
        sink.warning(WAIT_FOR_COMPACTION);
        return Dispatch::Done;
    }
    Dispatch::Host(HostAction::Reload)
}
