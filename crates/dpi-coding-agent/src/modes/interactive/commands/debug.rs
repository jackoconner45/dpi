// `/debug`: write the rendered screen and the agent's messages to a log file, `handleDebugCommand`.
//
// The dump exists to answer "what did the user actually see" from a bug report, so it records the
// terminal size, every rendered line with its visible width (an ANSI-styled line's byte length is not
// its width) and each message as the JSONL the session stores. The screen is handed in: only the host can
// render it.

use std::path::Path;

use crate::core::agent_session::AgentSession;

use super::context::{CommandSink, Dispatch};

/// Runs `/debug`.
pub fn handle(
    session: &AgentSession,
    environment: &super::context::CommandEnvironment<'_>,
    rendered_lines: &[String],
    now_iso: &str,
    sink: &dyn CommandSink,
) -> Dispatch {
    // `getDebugLogPath` is `{agentDir}/{appName}-debug.log`; the directory comes from the environment so
    // a test can point it at a temporary one.
    let path = format!(
        "{}/{}-debug.log",
        environment.agent_dir, environment.app_name
    );
    let mut data = String::new();
    data.push_str(&format!("Debug output at {now_iso}\n"));
    data.push_str(&format!(
        "Terminal: {}x{}\n",
        environment.terminal_columns, environment.terminal_rows
    ));
    data.push_str(&format!("Total lines: {}\n\n", rendered_lines.len()));
    data.push_str("=== All rendered lines with visible widths ===\n");
    for (index, line) in rendered_lines.iter().enumerate() {
        let width = dpi_tui::width::visible_width(line);
        let escaped = serde_json::to_string(line).unwrap_or_default();
        data.push_str(&format!("[{index}] (w={width}) {escaped}\n"));
    }
    data.push_str("\n=== Agent messages (JSONL) ===\n");
    for message in session.messages() {
        data.push_str(&serde_json::to_string(&message).unwrap_or_default());
        data.push('\n');
    }
    data.push('\n');

    if let Some(parent) = Path::new(&path).parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        sink.error(&format!("Failed to write debug log: {error}"));
        return Dispatch::Done;
    }
    match std::fs::write(&path, data) {
        Ok(()) => sink.status_pair("✓ Debug log written", &path),
        Err(error) => sink.error(&format!("Failed to write debug log: {error}")),
    }
    Dispatch::Done
}
