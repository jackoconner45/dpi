// The state and callbacks that mount `/scoped-models` over the session and the settings document.
//
// `showModelsSelector` in `interactive-mode.ts` builds the list from three inputs: every model the runtime
// offers, the session's current cycle list, and the `enabledModels` patterns in settings (resolved through
// `resolveModelScopeFromModels`, with unmatched patterns kept so the user can see them). Every change
// rewrites the session's cycle list; saving rewrites `enabledModels`, dropping the key when every model is
// enabled, because that is what "no restriction" means.
//
// A change cannot reach the session's cycle list through the handle the UI thread holds: `setScopedModels`
// is the session's own mutator, and the agent loop owns the mutable session. So a change is a callback the
// host forwards, and [`session_models_for`] is the rule it applies.

use std::collections::HashSet;
use std::rc::Rc;

use dpi_ai_core::Model;
use serde_json::Value as Json;

use crate::core::agent_session::AgentSession;
use crate::core::agent_session::seams::ScopedModel;
use crate::core::model_resolver::{ModelScopeDiagnosticCode, resolve_model_scope_from_models};
use crate::modes::interactive::components::scoped_models_selector::{
    EnabledIds, ScopedModelsCallbacks, ScopedModelsConfig,
};
use crate::modes::interactive::components::settings_menu::SettingsMenuSettings;

/// The ids `enabledModels` resolves to, or `None` when it sets no restriction.
///
/// A pattern that matches nothing is kept as an id, so the selector shows the pattern that does nothing
/// instead of silently dropping it; that is `configuredEnabledIds`'s `no-match` branch.
#[must_use]
pub fn configured_enabled_ids(patterns: Option<&[String]>, models: &[Model]) -> EnabledIds {
    let patterns = patterns.filter(|patterns| !patterns.is_empty())?;
    let resolved = resolve_model_scope_from_models(patterns, models);
    let mut ids: Vec<String> = resolved
        .scoped_models
        .iter()
        .map(|scoped| format!("{}/{}", scoped.model.provider.as_str(), scoped.model.id))
        .collect();
    for diagnostic in &resolved.diagnostics {
        if diagnostic.code == ModelScopeDiagnosticCode::NoMatch
            && !ids.contains(&diagnostic.pattern)
        {
            ids.push(diagnostic.pattern.clone());
        }
    }
    Some(ids)
}

/// `showModelsSelector`'s initial configuration.
#[must_use]
pub fn config(
    session: &AgentSession,
    configured_patterns: Option<Vec<String>>,
) -> ScopedModelsConfig {
    let all_models = session.dependencies().models.available_models();
    let enabled_model_ids = if session.scoped_models().is_empty() {
        configured_enabled_ids(configured_patterns.as_deref(), &all_models)
    } else {
        Some(
            session
                .scoped_models()
                .iter()
                .map(|scoped| format!("{}/{}", scoped.model.provider.as_str(), scoped.model.id))
                .collect(),
        )
    };
    ScopedModelsConfig {
        all_models,
        enabled_model_ids,
        refresh_status: Some("Refreshing model catalogs…".to_owned()),
    }
}

/// The cycle list a selection means, `updateSessionModels`'s rule.
///
/// A list that names a real model but not every model becomes the cycle list; anything else - every model,
/// an empty list, a list of ids that no longer exist - means "no restriction", which the original spells
/// as an empty cycle list.
#[must_use]
pub fn session_models_for(enabled_ids: Option<&[String]>, models: &[Model]) -> Vec<ScopedModel> {
    let Some(enabled_ids) = enabled_ids else {
        return Vec::new();
    };
    let available: HashSet<String> = models
        .iter()
        .map(|model| format!("{}/{}", model.provider.as_str(), model.id))
        .collect();
    let has_enabled_available = enabled_ids.iter().any(|id| available.contains(id));
    let all_enabled = !available.is_empty() && available.iter().all(|id| enabled_ids.contains(id));
    if has_enabled_available && !all_enabled {
        let patterns: Vec<String> = enabled_ids.to_vec();
        resolve_model_scope_from_models(&patterns, models)
            .scoped_models
            .into_iter()
            .map(|scoped| ScopedModel {
                model: scoped.model,
                thinking_level: scoped.thinking_level,
            })
            .collect()
    } else {
        Vec::new()
    }
}

/// The `enabledModels` value a save means: every model enabled drops the key.
///
/// `None` is the original's `undefined`, which `save()` omits from the file. The port's `SettingsManager`
/// has no global-path removal, so [`persist`] writes `null`; every reader treats a non-array as "no
/// patterns", which is the behaviour, and the deviation is stated where it happens.
#[must_use]
pub fn patterns_for(enabled_ids: Option<&[String]>, models: &[Model]) -> Option<Vec<String>> {
    let enabled_ids = enabled_ids?;
    let all_enabled = !models.is_empty()
        && enabled_ids.len() == models.len()
        && models.iter().all(|model| {
            enabled_ids.contains(&format!("{}/{}", model.provider.as_str(), model.id))
        });
    (!all_enabled).then(|| enabled_ids.to_vec())
}

/// What the selector's callbacks can reach of the host.
#[derive(Clone)]
pub struct ScopedModelsHost {
    /// The selection changed; the host replaces the session's cycle list.
    pub on_change: Rc<dyn Fn(EnabledIds)>,
    /// The user saved; receives the patterns, or `None` when every model is enabled.
    pub on_persist: Rc<dyn Fn(Option<Vec<String>>)>,
    /// The user cancelled; the host closes the selector.
    pub close: Rc<dyn Fn()>,
}

/// `showModelsSelector`'s callbacks.
#[must_use]
pub fn callbacks(models: Vec<Model>, host: ScopedModelsHost) -> ScopedModelsCallbacks {
    let persist_models = models;
    let change_host = host.clone();
    let persist_host = host.clone();
    ScopedModelsCallbacks {
        on_change: Box::new(move |enabled_ids| (change_host.on_change)(enabled_ids)),
        on_persist: Box::new(move |enabled_ids| {
            let patterns = patterns_for(enabled_ids.as_deref(), &persist_models);
            (persist_host.on_persist)(patterns);
        }),
        on_cancel: Box::new(move || (host.close)()),
    }
}

/// The settings write a save performs.
pub fn persist(
    store: &dyn SettingsMenuSettings,
    patterns: Option<Vec<String>>,
) -> Result<(), String> {
    // `undefined` in the original. `null` is the closest a settings document has, and every reader of
    // `enabledModels` treats a non-array as absent.
    let value = match patterns {
        Some(patterns) => Json::Array(patterns.into_iter().map(Json::String).collect()),
        None => Json::Null,
    };
    store.set("enabledModels", value)
}
