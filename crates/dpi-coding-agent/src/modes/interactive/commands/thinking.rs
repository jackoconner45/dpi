// `/thinking [level]`: set one level by name, or open the selector, `handleThinkingCommand`.
//
// The name is matched case-insensitively against the levels the current model supports, and the error
// lists exactly those - a level the model cannot use is not offered and not accepted.

use crate::core::agent_session::AgentSession;
use crate::core::agent_session::config::ModelMutationOptions;

use super::context::{CommandSink, Dispatch, HostAction, Selector};

/// Runs `/thinking [level]`.
pub fn handle(session: &AgentSession, search: Option<&str>, sink: &dyn CommandSink) -> Dispatch {
    let Some(search) = search else {
        return Dispatch::Host(HostAction::Open(Selector::Thinking));
    };

    let levels = session.available_thinking_levels();
    let normalized = search.trim().to_lowercase();
    let selected = levels
        .iter()
        .copied()
        .find(|level| dpi_ai::models::thinking_level_name(*level) == normalized);
    let Some(level) = selected else {
        let available = levels
            .iter()
            .map(|level| dpi_ai::models::thinking_level_name(*level))
            .collect::<Vec<_>>()
            .join(", ");
        sink.error(&format!(
            "Unknown thinking level \"{search}\". Available levels: {available}."
        ));
        return Dispatch::Done;
    };

    session.set_thinking_level(level, ModelMutationOptions::default());
    sink.status(&format!(
        "Thinking level: {}",
        dpi_ai::models::thinking_level_name(level)
    ));
    Dispatch::Done
}
