// `/export`: write the session to HTML, or to JSONL when the path says so, `handleExportCommand`.
//
// The format is chosen by the path's extension, not by a flag: `.jsonl` writes the branch as the store's
// own entries, anything else (including no path) writes the standalone HTML document. Both go through the
// session's exporter seam, so a host without one reports that instead of writing a half document.

use crate::core::agent_session::AgentSession;

use super::context::{CommandSink, Dispatch};

/// Runs `/export [path]`.
pub fn handle(
    session: &AgentSession,
    path: Option<&str>,
    theme_name: Option<&str>,
    sink: &dyn CommandSink,
) -> Dispatch {
    let exported = if path.is_some_and(|path| path.ends_with(".jsonl")) {
        session.export_to_jsonl(path)
    } else {
        session.export_to_html(path, theme_name)
    };
    match exported {
        Ok(file) => sink.status(&format!("Session exported to: {file}")),
        Err(error) => sink.error(&format!("Failed to export session: {error}")),
    }
    Dispatch::Done
}
