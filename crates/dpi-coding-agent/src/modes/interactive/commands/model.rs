// `/model [query]`: switch to an exact model, or open the selector pre-filled, `handleModelCommand`.
//
// An exact reference (`provider/id`, an id, or a unique name) switches immediately; anything else opens
// the selector with the text as its search, which is what makes `/model claude` a filtered list rather
// than an error. The switch is not persisted: `/model` changes this session, and the selector's
// "select as default" action is what writes the default.

use crate::core::agent_session::AgentSession;
use crate::core::agent_session::config::ModelMutationOptions;
use crate::core::model_resolver::find_exact_model_reference_match;

use super::context::{CommandSink, Dispatch, HostAction, Selector};

/// Runs `/model [query]`.
pub async fn handle(
    session: &AgentSession,
    search: Option<&str>,
    sink: &dyn CommandSink,
) -> Dispatch {
    let Some(search) = search else {
        return Dispatch::Host(HostAction::Open(Selector::Model { search: None }));
    };

    let scoped = session.scoped_models();
    let candidates = if scoped.is_empty() {
        session.dependencies().models.available_models()
    } else {
        scoped.iter().map(|scoped| scoped.model.clone()).collect()
    };
    let Some(model) = find_exact_model_reference_match(search, &candidates) else {
        return Dispatch::Host(HostAction::Open(Selector::Model {
            search: Some(search.to_owned()),
        }));
    };

    match session
        .set_model(model.clone(), ModelMutationOptions::default())
        .await
    {
        Ok(()) => sink.status(&format!("Model: {}", model.id)),
        Err(error) => sink.error(&error.to_string()),
    }
    Dispatch::Done
}
