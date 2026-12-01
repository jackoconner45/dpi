// `/compact`: compact the context, optionally with custom instructions, `handleCompactCommand`.
//
// Every failure is a published event, not a return value the command shows: the compaction path reports
// its own progress and its own errors in the transcript, so this handler returns nothing on failure.

use crate::core::agent_session::AgentSession;

use super::context::Dispatch;

/// Runs `/compact [instructions]`.
pub async fn handle(session: &AgentSession, instructions: Option<&str>) -> Dispatch {
    let _ = session.compact(instructions).await;
    Dispatch::Done
}
