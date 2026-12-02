// Model and thinking-level selection: what the user picked, what the branch recorded, and how a
// model-specific default is clamped to the model's abilities.
//
// Two records live in the transcript rather than in memory, because a resume has to restore them:
// `model_change` and `thinking_level_change`. The subtle part is *when* to write one.
//
// ## Recording a selection is a repair, not a write
//
// `_recordModelSelection` does not write the current model on every prompt. It writes one only when the
// branch's latest selection is on *another* branch (tree navigation leaves the newest `model_change`
// behind), because otherwise a prompt would append a `model_change` on every turn. Two further rules:
//
//   * A response cannot record a *virtual* selection - it names a physical model - so a virtual
//     selection is recorded whenever the branch implies anything else.
//   * A physical selection is recorded only when the branch holds a virtual one. Checking a physical
//     selection against responses would rewrite it on every prompt while `prepareRequest` redirects to
//     another model, which is exactly the churn this rule prevents.
//
// The thinking level's rule is symmetric but has its own trap: the recorded level is compared *after*
// clamping to the current model, so a level that was clamped on resume (`xhigh` running as `high`) is
// not recorded over the requested one.
//
// ## Why clamping is `dpi-ai`'s
//
// `clampThinkingLevel` searches the model's supported levels; getting it wrong changes what every
// request asks for, so it is the same function the provider adapters use (`dpi_ai::models::clamp_thinking_level`
// and the extended-level table in `dpi_ai::agent_loop_helpers`).

use dpi_ai_core::ModelThinkingLevel;

use crate::core::agent_session::config::{CycleDirection, ModelCycleResult, next_cycle_index};
use crate::core::agent_session::seams::{ModelCatalog, ScopedModel, SessionEntry, SettingsStore};
use crate::defaults::{DEFAULT_THINKING_LEVEL, THINKING_LEVEL_OPTIONS};

/// The levels a model accepts, `getSupportedThinkingLevels`.
///
/// A session with no model offers every level, because the provider clamps a request to what the model
/// supports and a selector with no model must not claim the model has none.
#[must_use]
pub fn available_levels(model: Option<&dpi_ai_core::Model>) -> Vec<ModelThinkingLevel> {
    match model {
        Some(model) => dpi_ai::agent_loop_helpers::supported_thinking_levels(model),
        None => THINKING_LEVEL_OPTIONS.to_vec(),
    }
}

/// The effective level for a request, `clampThinkingLevel`.
///
/// A level the model supports is kept; one it does not degrades to the nearest it has, searching upward
/// first (a stronger level is closer than dropping to a weaker one) and then downward. With no model
/// there is nothing to clamp against, so the level is returned unchanged and `off` can never be
/// produced by an accident.
#[must_use]
pub fn clamp_level(
    model: Option<&dpi_ai_core::Model>,
    level: ModelThinkingLevel,
) -> ModelThinkingLevel {
    match model {
        Some(model) => dpi_ai::models::clamp_thinking_level(model, level),
        None => level,
    }
}

/// The level a model switch should select, `_getThinkingLevelForModelSwitch`.
///
/// Priority, in the original's order: an explicitly requested level; the per-model default the user set;
/// then the global default; then the level already in effect; then `medium`. A model with a per-model
/// default gets it even when the global default says otherwise, which is what makes switching back and
/// forth between two models stable.
#[must_use]
pub fn level_for_model_switch(
    settings: &dyn SettingsStore,
    model: Option<&dpi_ai_core::Model>,
    explicit: Option<ModelThinkingLevel>,
    current: ModelThinkingLevel,
) -> ModelThinkingLevel {
    if let Some(explicit) = explicit {
        return explicit;
    }
    if let Some(model) = model {
        if let Some(level) = settings.model_thinking_level(model.provider.as_str(), &model.id) {
            return level;
        }
    }
    settings.default_thinking_level().unwrap_or(current)
}

/// The recorded model on a branch, `getBranchSelection`'s answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchSelection {
    /// The provider the branch last selected.
    pub provider: String,
    /// The model id it last selected.
    pub model_id: String,
}

/// The latest `model_change` on a branch.
#[must_use]
pub fn branch_selection(branch: &[SessionEntry]) -> Option<BranchSelection> {
    branch.iter().rev().find_map(|entry| match entry {
        SessionEntry::ModelChange {
            provider, model_id, ..
        } => Some(BranchSelection {
            provider: provider.clone(),
            model_id: model_id.clone(),
        }),
        _ => None,
    })
}

/// The latest `thinking_level_change` on a branch.
#[must_use]
pub fn branch_thinking_level(branch: &[SessionEntry]) -> Option<ModelThinkingLevel> {
    branch.iter().rev().find_map(|entry| match entry {
        SessionEntry::ThinkingLevelChange { level, .. } => Some(*level),
        _ => None,
    })
}

/// Whether the branch should record the current selection, `_recordModelSelection`'s decision.
///
/// `current_is_virtual` and `recorded_is_virtual` are separate flags because the rules differ: a virtual
/// selection is recorded whenever the branch disagrees, a physical one only against a virtual record.
/// Returns the `(provider, model_id)` to append, or `None` when the branch already says it.
#[must_use]
pub fn selection_to_record(
    current: &dpi_ai_core::Model,
    current_is_virtual: bool,
    branch: &[SessionEntry],
    models: &dyn ModelCatalog,
) -> Option<(String, String)> {
    let recorded = branch_selection(branch)?;
    if recorded.provider == current.provider.as_str() && recorded.model_id == current.id {
        return None;
    }
    let recorded_model = models.get_model(&recorded.provider, &recorded.model_id);
    let recorded_is_virtual = recorded_model
        .as_ref()
        .is_some_and(|model| models.is_virtual(model));
    if current_is_virtual || recorded_is_virtual {
        Some((current.provider.to_string(), current.id.clone()))
    } else {
        None
    }
}

/// Whether the branch should record the current thinking level, `_recordThinkingLevel`'s decision.
///
/// The comparison is after clamping, so a level the current model cannot express is not re-recorded on
/// every prompt: `xhigh` clamped to `high` already reads as `high` on the branch, and no write follows.
#[must_use]
pub fn level_to_record(
    branch: &[SessionEntry],
    current: ModelThinkingLevel,
    model: Option<&dpi_ai_core::Model>,
) -> Option<ModelThinkingLevel> {
    let recorded = branch_thinking_level(branch)?;
    let available = available_levels(model);
    let effective = if available.contains(&recorded) {
        recorded
    } else {
        clamp_level(model, recorded)
    };
    (effective != current).then_some(current)
}

/// The index of `model` in `models`, comparing provider and id.
#[must_use]
pub fn index_of(models: &[dpi_ai_core::Model], model: Option<&dpi_ai_core::Model>) -> i64 {
    let Some(model) = model else {
        return -1;
    };
    match models
        .iter()
        .position(|candidate| candidate.provider == model.provider && candidate.id == model.id)
    {
        Some(index) => i64::try_from(index).unwrap_or(-1),
        None => -1,
    }
}

/// The next model a cycle moves to, `cycleModel`.
///
/// `scoped` is the `--models` list, filtered to models that are still available: a model the provider
/// dropped must not be selectable, and the original filters for the same reason. The returned entry is
/// the selected model plus the level to request, which for a scoped entry may be the entry's own.
#[must_use]
pub fn next_model(
    scoped: &[ScopedModel],
    available: &[dpi_ai_core::Model],
    current: Option<&dpi_ai_core::Model>,
    direction: CycleDirection,
) -> Option<ModelCycleResult> {
    if !scoped.is_empty() {
        let usable: Vec<&ScopedModel> = scoped
            .iter()
            .filter(|entry| {
                available.iter().any(|model| {
                    model.provider == entry.model.provider && model.id == entry.model.id
                })
            })
            .collect();
        let candidates: Vec<dpi_ai_core::Model> =
            usable.iter().map(|entry| entry.model.clone()).collect();
        let index = index_of(&candidates, current);
        let next = next_cycle_index(index, candidates.len(), direction)?;
        let entry = usable[next];
        return Some(ModelCycleResult {
            model: entry.model.clone(),
            // The caller clamps; the level reported is the one the entry asks for.
            thinking_level: entry.thinking_level.unwrap_or(DEFAULT_THINKING_LEVEL),
            is_scoped: true,
        });
    }

    let index = index_of(available, current);
    let next = next_cycle_index(index, available.len(), direction)?;
    Some(ModelCycleResult {
        model: available[next].clone(),
        thinking_level: DEFAULT_THINKING_LEVEL,
        is_scoped: false,
    })
}

/// Whether a model supports reasoning at all, `supportsThinking`.
#[must_use]
pub fn supports_thinking(model: Option<&dpi_ai_core::Model>) -> bool {
    model.is_some_and(|model| model.reasoning)
}

/// The next thinking level a cycle moves to, `cycleThinkingLevel`.
///
/// `None` when the model does not reason: a cycle through a set of one (`off`) would be a no-op, and the
/// original refuses rather than returning the current level, so a UI can leave the key unbound.
#[must_use]
pub fn next_thinking_level(
    model: Option<&dpi_ai_core::Model>,
    current: ModelThinkingLevel,
) -> Option<ModelThinkingLevel> {
    if !supports_thinking(model) {
        return None;
    }
    let levels = available_levels(model);
    if levels.is_empty() {
        return None;
    }
    let index = levels
        .iter()
        .position(|level| *level == current)
        .unwrap_or(0);
    levels.get((index + 1) % levels.len()).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::{JsNumber, Model};

    fn model(id: &str, reasoning: bool) -> Model {
        Model {
            id: id.to_owned(),
            reasoning,
            ..Model::default()
        }
    }

    #[test]
    fn a_model_without_reasoning_offers_only_off_and_cannot_cycle() {
        let plain = model("plain", false);
        assert_eq!(
            available_levels(Some(&plain)),
            vec![ModelThinkingLevel::Off]
        );
        assert_eq!(
            next_thinking_level(Some(&plain), ModelThinkingLevel::Off),
            None
        );
    }

    #[test]
    fn a_reasoning_model_cycles_through_its_levels_and_wraps() {
        let reasoning = model("r", true);
        let levels = available_levels(Some(&reasoning));
        let mut level = ModelThinkingLevel::Off;
        for _ in 0..levels.len() {
            level = next_thinking_level(Some(&reasoning), level).expect("a level follows");
        }
        assert_eq!(level, ModelThinkingLevel::Off);
    }

    #[test]
    fn no_model_offers_every_level() {
        assert_eq!(available_levels(None).len(), THINKING_LEVEL_OPTIONS.len());
    }

    #[test]
    fn a_single_entry_scope_still_selects_its_model_when_the_selection_is_outside_it() {
        let only = ScopedModel {
            model: model("a", false),
            thinking_level: None,
        };
        let scoped = vec![only];
        let available = vec![model("a", false), model("b", false)];
        let result = next_model(
            &scoped,
            &available,
            Some(&available[1]),
            CycleDirection::Forward,
        )
        .expect("the only entry is selectable");
        assert_eq!(result.model.id, "a");
        assert!(result.is_scoped);

        // The same selection from inside the scope has nowhere to go.
        assert_eq!(
            next_model(
                &scoped,
                &available,
                Some(&available[0]),
                CycleDirection::Forward
            ),
            None
        );
    }

    #[test]
    fn cycling_without_a_scope_walks_every_available_model() {
        let available = vec![model("a", false), model("b", false), model("c", false)];
        let result = next_model(
            &[],
            &available,
            Some(&available[0]),
            CycleDirection::Backward,
        )
        .expect("wraps to the last");
        assert_eq!(result.model.id, "c");
        assert!(!result.is_scoped);
    }

    #[test]
    fn a_scoped_model_the_provider_dropped_is_skipped() {
        let scoped = vec![
            ScopedModel {
                model: model("dropped", false),
                thinking_level: None,
            },
            ScopedModel {
                model: model("kept", false),
                thinking_level: Some(ModelThinkingLevel::High),
            },
        ];
        let available = vec![model("kept", false)];
        let result =
            next_model(&scoped, &available, None, CycleDirection::Forward).expect("the kept entry");
        assert_eq!(result.model.id, "kept");
        assert_eq!(result.thinking_level, ModelThinkingLevel::High);
    }

    #[test]
    fn a_branch_records_only_what_it_does_not_already_say() {
        let branch = vec![SessionEntry::ModelChange {
            id: "m".to_owned(),
            provider: "p".to_owned(),
            model_id: "a".to_owned(),
        }];
        assert_eq!(
            branch_selection(&branch).map(|s| s.model_id),
            Some("a".to_owned())
        );
        assert_eq!(branch_thinking_level(&branch), None);
        assert_eq!(
            level_to_record(
                &[
                    SessionEntry::ThinkingLevelChange {
                        id: "t".to_owned(),
                        level: ModelThinkingLevel::High,
                    },
                    SessionEntry::ThinkingLevelChange {
                        id: "u".to_owned(),
                        level: ModelThinkingLevel::Low,
                    },
                ],
                ModelThinkingLevel::Low,
                None,
            ),
            None
        );
    }

    #[test]
    fn a_level_the_model_cannot_express_is_not_re_recorded() {
        // `max` recorded, model offers only `off`; clamping gives `off`, which is the current level,
        // so nothing is appended - the record stays the user's request.
        let branch = vec![SessionEntry::ThinkingLevelChange {
            id: "t".to_owned(),
            level: ModelThinkingLevel::Max,
        }];
        let plain = Model {
            context_window: JsNumber::new(1000.0),
            ..model("plain", false)
        };
        assert_eq!(
            level_to_record(&branch, ModelThinkingLevel::Off, Some(&plain)),
            None
        );
    }
}
