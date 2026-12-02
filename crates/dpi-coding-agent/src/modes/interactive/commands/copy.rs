// `/copy`: put the last assistant message on the clipboard, `handleCopyCommand`.

use crate::core::agent_session::AgentSession;

use super::context::{Clipboard, CommandSink, Dispatch};

/// Runs `/copy`.
///
/// The two messages are the original's exactly: nothing to copy is an error, and a successful copy is a
/// status line. A clipboard failure shows the platform's message unchanged, because that message is what
/// tells the user which clipboard tool is missing.
pub async fn handle(
    session: &AgentSession,
    clipboard: &dyn Clipboard,
    sink: &dyn CommandSink,
) -> Dispatch {
    let Some(text) = session.last_assistant_text() else {
        sink.error("No agent messages to copy yet.");
        return Dispatch::Done;
    };
    match clipboard.copy(&text).await {
        Ok(()) => sink.status("Copied last agent message to clipboard"),
        Err(error) => sink.error(&error),
    }
    Dispatch::Done
}
