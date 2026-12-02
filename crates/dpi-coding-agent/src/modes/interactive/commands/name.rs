// `/name`: show or set the session's display name, `handleNameCommand`.
//
// The name is written through the session so the change is persisted and published; reading it back
// afterwards is what lets the command report a name the store normalised (a newline becomes a space).

use crate::core::agent_session::AgentSession;

use super::context::{CommandSink, Dispatch};

/// Runs `/name [name]`.
pub fn handle(session: &AgentSession, name: &str, sink: &dyn CommandSink) -> Dispatch {
    if name.is_empty() {
        match session.session_name() {
            Some(current) => sink.status(&format!("Session name: {current}")),
            None => sink.warning("Usage: /name <name>"),
        }
        return Dispatch::Done;
    }

    session.set_session_name(name);
    let stored = session.session_name();
    if let Some(stored) = &stored
        && stored != name
    {
        sink.warning(&format!(
            "Session name was normalized from {} to {}",
            quoted(name),
            quoted(stored)
        ));
    }
    let display = stored.unwrap_or_else(|| name.to_owned());
    sink.status(&format!("Session name set: {display}"));
    Dispatch::Done
}

/// `JSON.stringify(name)`: the double-quoted, escaped form both names are shown in.
fn quoted(name: &str) -> String {
    serde_json::to_string(name).unwrap_or_else(|_| format!("\"{name}\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_quoted_the_way_the_original_reports_it() {
        assert_eq!(quoted("plain"), "\"plain\"");
        assert_eq!(quoted("a\"b"), "\"a\\\"b\"");
    }
}
