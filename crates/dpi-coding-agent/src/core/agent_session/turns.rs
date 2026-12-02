// The turn loop: what runs between a prompt and the session's next idle moment.
//
// The original's `_startRun` is the whole control flow, and it is worth stating plainly because every
// subtlety in this file comes from it:
//
// ```text
// start a run
//   prepare the run: compact if needed, before_agent_start, prompt + tool loadout, starting messages
//   agent.prompt(messages)                 <- the loop runs to agent_end
//   loop:
//     handle the post-run state            <- retry? compaction? queued messages?
//       yes and continue                   -> agent.continue()
//     run the agent_before_settle boundary <- handlers may append and ask for one more request
//       yes                                -> agent.continue()
//     no                                   -> stop
//   finally: flush pending, emit agent_settled
// ```
//
// ## Why the loop is a `while` over two hooks and not one
//
// `_handlePostAgentRun` and `_runBeforeSettleBoundary` are asked in that order, and the difference
// matters: the first decides whether to keep going for a *retry, a compaction or an ordinary queued
// message*, which are all things the loop can act on by itself. The second only runs once the loop would
// stop, and it dispatches an extension event whose handler may append entries. An extension that appends a
// message must not do so while a retry is pending, because the retry's omission of the failed attempt would
// then land after it.
//
// ## Why every request is prepared through the projection
//
// `prepare_request` replaces the request's context with the store's projection. The agent's own transcript
// is append-only and cannot express a compaction or a context edit, so a request built from it would carry
// history a compaction removed. Doing it in the hook rather than after each mutation is what keeps the two
// in step: there is one place the request's messages come from.
//
// ## Two behaviours that have to happen in the hook, not before it
//
//   * **A virtual model is routed here**, because only the request knows whether it starts a turn (a
//     message the user wrote) or continues one, and a router's decision depends on that.
//   * **A threshold compaction before the request** is here for the same reason: it must judge the
//     projection the request will carry, and after routing it must judge the routed model's window.

use dpi_agent::hooks::{
    AgentContext, AgentLoopTurnUpdate, AgentRequestUpdate, PrepareRequestContext,
    ThinkingLevelUpdate,
};
use dpi_agent::{AgentMessage, CancelToken, TurnDecision};
use dpi_ai_core::ModelThinkingLevel;

use crate::core::agent_session::agent_session::SessionCore;
use crate::core::agent_session::checkpoints::BoundaryKind;
use crate::core::agent_session::compaction::{CompactionCase, CompactionEvidence};
use crate::core::agent_session::config::CompactionReason;
use crate::core::agent_session::hooks::{model_thinking_level, thinking_level_option};
use crate::core::agent_session::seams::{ModelRouteReason, ModelRouteRequest, SessionEntry};
use crate::messages::convert_to_llm;

/// `prepare_request`: replaces the request's context with the session projection, routes a virtual model
/// and runs a threshold compaction when the projection has outgrown the window.
///
/// The failed response is taken from the session state here rather than read: a retry request repeats what
/// the previous one failed on, and reading it twice would route the second request as a continuation.
pub(crate) async fn prepare_request(
    core: &SessionCore,
    request: &PrepareRequestContext,
    signal: &CancelToken,
) -> Option<AgentRequestUpdate> {
    let failed = core.shared.with(|state| state.failed_response.clone());
    if failed.is_some() {
        core.shared.with(|state| state.failed_response = None);
    }

    let (previous, context) = {
        let projection = core.deps.store.projection();
        let canonical = AgentContext {
            messages: projection.messages.clone(),
            // `context.tools` keeps the executable implementations; the system messages declare what the
            // model may call.
            tools: request.context.tools.clone(),
        };
        (None::<AgentRequestUpdate>, canonical)
    };
    let model = previous
        .as_ref()
        .and_then(|update| update.model.clone())
        .or_else(|| core.model())
        .unwrap_or_else(|| request.model.clone());
    let level = previous
        .as_ref()
        .and_then(|update| update.thinking_level)
        .map_or_else(
            || model_thinking_level(request.thinking_level),
            |level| model_thinking_level(level.to_option()),
        );
    if !core.deps.models.is_virtual(&model) {
        return Some(AgentRequestUpdate {
            context: Some(context),
            model: Some(model),
            thinking_level: Some(level_update(level)),
        });
    }

    // A routed request: the selection stays in agent state, and only this request uses the physical
    // model. A request is a *user turn* when a user message appeared after the last assistant response,
    // which is what decides whether a router treats it as fresh input or a continuation. Extension
    // messages can follow a user's, so the test is "some user message after the last response".
    let last_response = context
        .messages
        .iter()
        .rposition(|message| message.role() == "assistant");
    let user_turn = context
        .messages
        .iter()
        .skip(last_response.map_or(0, |index| index + 1))
        .any(|message| message.role() == "user");
    let reason = match (failed.is_some(), user_turn) {
        (true, _) => ModelRouteReason::Retry,
        (false, true) => ModelRouteReason::User,
        (false, false) => ModelRouteReason::Continuation,
    };
    let route_request = ModelRouteRequest {
        model: model.clone(),
        thinking_level: level,
        reason,
        previous: core.routed_model(),
        failed: failed.as_ref().map(|message| dpi_ai_core::Model {
            id: message.model.clone(),
            provider: message.provider.clone(),
            ..model.clone()
        }),
        state: None,
        messages: convert_to_llm(&context.messages),
    };
    let route = match core.deps.models.resolve_model(route_request, signal).await {
        Ok(route) => route,
        // A routing failure ends the run with the runtime's message, which is the original's behaviour: a
        // rejection from `prepareRequest` surfaces as an error response.
        Err(message) => {
            core.deps
                .extensions
                .report_error(crate::extensions::ExtensionError::new(
                    "<runtime>",
                    "prepare_request",
                    message,
                ));
            return Some(AgentRequestUpdate {
                context: Some(context),
                model: Some(model),
                thinking_level: Some(level_update(level)),
            });
        }
    };

    let mut context = context;
    if core.exceeds_compaction_threshold(&route.model, &core.deps.store.projection()) {
        core.run_auto_compaction(CompactionReason::Threshold, false, signal)
            .await;
        context.messages = core.deps.store.projection().messages;
    }
    Some(AgentRequestUpdate {
        context: Some(context),
        model: Some(route.model),
        thinking_level: Some(level_update(route.thinking_level)),
    })
}

/// `prepare_next_turn`: compacts before the next assistant response and rebuilds the prompt and loadout.
///
/// The returned `messages` list is the system-message patch that tells the model its prompt or tool set
/// changed. It is `None` when nothing changed, which is the common case: the patch costs a turn only when
/// the loadout or the prompt really moved.
pub(crate) async fn prepare_next_turn(
    core: &SessionCore,
    turn: &dpi_agent::AgentTurnContext,
    signal: &CancelToken,
) -> Option<AgentLoopTurnUpdate> {
    let mut context = turn.context.clone();
    let projection = core.deps.store.projection();
    if core.exceeds_compaction_threshold_some(&projection) {
        core.run_auto_compaction(CompactionReason::Threshold, false, signal)
            .await;
    }
    context.messages = core.deps.store.projection().messages;

    let run_options = core.shared.with(|state| {
        state
            .run_prompt_options
            .clone()
            .unwrap_or_else(|| state.base_prompt_options.clone())
    });
    let mut options = run_options;
    options.selected_tools = core.active_tool_names();
    let hidden: Vec<String> = {
        // The declarations a loadout hook hid are re-read here, because the hook may have changed them
        // while the turn ran.
        core.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .hidden_declarations()
            .iter()
            .cloned()
            .collect()
    };
    options.hidden_tools = hidden;

    let patch = core.prompt_patch(&options, &context.messages);
    core.shared
        .with(|state| state.run_prompt_options = Some(options));

    Some(AgentLoopTurnUpdate {
        context: Some(AgentContext {
            messages: context.messages,
            tools: core.agent.tools(),
        }),
        messages: patch.into_iter().collect(),
        model: core.model(),
        thinking_level: Some(level_update(core.thinking_level())),
    })
}

/// The turn update for a level, where `off` is `Off` and not an absent field.
fn level_update(level: ModelThinkingLevel) -> ThinkingLevelUpdate {
    match thinking_level_option(level) {
        Some(level) => ThinkingLevelUpdate::Level(level),
        None => ThinkingLevelUpdate::Off,
    }
}

/// The only place the session's event loop is driven.
///
/// A run is `agent.prompt` followed by zero or more `agent.continue` calls, and this is that sequence. It is
/// `pub(crate)` because only `start_run` uses it, and it takes the run's starting messages rather than
/// building them, so `prepare_run` and this stay separately testable.
pub(crate) async fn drive_run(core: &SessionCore, messages: Vec<AgentMessage>) {
    let result = core.agent.prompt_messages(messages).await;
    if let Err(error) = result {
        // A refused prompt means a run was already in flight, which the session's own phase check prevents.
        // It is reported as an extension error rather than panicking: the run has already happened.
        core.deps
            .extensions
            .report_error(crate::extensions::ExtensionError::new(
                "<runtime>",
                "prompt",
                error.to_string(),
            ));
        return;
    }
    loop {
        if core.shared.with(|state| state.abort_requested()) {
            break;
        }
        if post_agent_run(core).await {
            if core.shared.with(|state| state.abort_requested()) {
                break;
            }
            if let Err(error) = core.agent.continue_run().await {
                if error != dpi_agent::AgentError::ContinueFromAssistant {
                    core.deps
                        .extensions
                        .report_error(crate::extensions::ExtensionError::new(
                            "<runtime>",
                            "continue",
                            error.to_string(),
                        ));
                }
                break;
            }
            continue;
        }
        if core.shared.with(|state| state.abort_requested()) {
            break;
        }
        if !run_before_settle_boundary(core).await {
            break;
        }
        if core.shared.with(|state| state.abort_requested()) {
            break;
        }
        if let Err(error) = core.agent.continue_run().await {
            if error != dpi_agent::AgentError::ContinueFromAssistant {
                core.deps
                    .extensions
                    .report_error(crate::extensions::ExtensionError::new(
                        "<runtime>",
                        "continue",
                        error.to_string(),
                    ));
            }
            break;
        }
    }
}

/// `_handlePostAgentRun`: whether the loop should continue after a run ended.
///
/// The order is the original's and each step is a return: an abort cancels, a retryable error retries, a
/// failure ends the retry budget, a compaction may continue, and a queued message continues. The
/// difference between "continue" and "end" here is whether `agent.continue()` is called, which is why every
/// branch answers a `bool` rather than returning a decision.
async fn post_agent_run(core: &SessionCore) -> bool {
    let message = core.shared.with(|state| state.last_assistant.take());
    if core.shared.with(|state| state.abort_requested()) {
        finish_cancelled_retry(core);
        return false;
    }
    let Some(message) = message else {
        return core.agent.has_queued_messages();
    };

    let message_model = core.model_for_message(&message);
    let selected = core.model();
    if crate::core::agent_session::retry::is_retryable(
        &message,
        message_model.as_ref(),
        selected.as_ref(),
    ) && prepare_retry(core, &message).await
    {
        if core.shared.with(|state| state.abort_requested()) {
            finish_cancelled_retry(core);
        }
        core.shared
            .with(|state| state.failed_response = Some(message));
        return !core.shared.with(|state| state.abort_requested());
    }
    if core.shared.with(|state| state.abort_requested()) {
        finish_cancelled_retry(core);
        return false;
    }

    let attempt = core.shared.with(|state| state.retry_attempt);
    if message.stop_reason == dpi_ai_core::StopReason::Error && attempt > 0 {
        core.publish(
            crate::core::agent_session::events::AgentSessionEvent::AutoRetryEnd {
                success: false,
                attempt,
                final_error: message.error_message.clone(),
            },
        );
        core.shared.with(|state| state.retry_attempt = 0);
    }

    if check_and_compact(core, &message).await {
        return !core.shared.with(|state| state.abort_requested());
    }
    !core.shared.with(|state| state.abort_requested()) && core.agent.has_queued_messages()
}

/// `_checkCompaction`: decides and runs one compaction for a finished message.
///
/// Returns whether the loop should continue, which is true only for the overflow-with-retry case: a threshold
/// compaction continues only when a message is already queued, because compaction alone does not warrant
/// another request.
async fn check_and_compact(core: &SessionCore, message: &dpi_ai_core::AssistantMessage) -> bool {
    let settings = core
        .deps
        .settings
        .compaction_settings(core.model().as_ref());
    let branch = core.deps.store.branch();
    let projection = core.deps.store.projection();
    let message_model = core.model_for_message(message);
    let selected = core.model();
    let message_entry_id = core.find_persisted_entry_id(message);
    let recovery_attempted = core.shared.with(|state| state.overflow_recovery_attempted);

    let evidence = CompactionEvidence {
        message,
        message_model: message_model.as_ref(),
        selected_model: selected.as_ref(),
        projection: &projection
            .entries
            .iter()
            .map(|entry| {
                use crate::core::agent_session::seams::ProjectedEntry;
                let ProjectedEntry { .. } = entry;
                SessionEntry::Other {
                    id: entry.source_entry_id.clone(),
                    kind: "projected".to_owned(),
                }
            })
            .collect::<Vec<_>>(),
        branch: &branch,
        message_entry_id: message_entry_id.as_deref(),
        recovery_attempted,
        settings,
        skip_aborted_check: true,
    };
    let case = crate::core::agent_session::compaction::plan(&evidence);
    match case {
        CompactionCase::None => false,
        CompactionCase::OverflowNoRetry => {
            core.run_auto_compaction(CompactionReason::Overflow, false, &CancelToken::new())
                .await
        }
        CompactionCase::Threshold => {
            core.run_auto_compaction(CompactionReason::Threshold, false, &CancelToken::new())
                .await;
            false
        }
        CompactionCase::OverflowWithRetry { explicit } => {
            if recovery_attempted {
                let error_message = if explicit {
                    "Context overflow recovery failed after one compact-and-retry attempt. Try reducing context or switching to a larger-context model.".to_owned()
                } else {
                    "Truncated response recovery failed after one compact-and-retry attempt."
                        .to_owned()
                };
                core.publish(
                    crate::core::agent_session::events::AgentSessionEvent::CompactionEnd {
                        reason: CompactionReason::Overflow,
                        result: None,
                        aborted: false,
                        will_retry: false,
                        error_message: Some(error_message.clone()),
                    },
                );
                core.emit_compaction_failed(
                    CompactionReason::Overflow,
                    Some(&error_message),
                    false,
                )
                .await;
                return false;
            }
            core.shared
                .with(|state| state.overflow_recovery_attempted = true);
            core.omit_recovery_attempt(message);
            let retry = core
                .run_auto_compaction(CompactionReason::Overflow, true, &CancelToken::new())
                .await;
            if retry {
                core.shared
                    .with(|state| state.failed_response = Some(message.clone()));
            }
            retry
        }
    }
}

/// `_prepareRetry`: sleeps the backoff and returns whether the retry should proceed.
async fn prepare_retry(core: &SessionCore, message: &dpi_ai_core::AssistantMessage) -> bool {
    let settings = core.deps.settings.retry_settings();
    let attempt = core.shared.with(|state| state.retry_attempt);
    let decision = crate::core::agent_session::retry::prepare(settings, attempt, message);
    let crate::core::agent_session::retry::RetryDecision::Retry {
        attempt,
        max_attempts,
        delay_ms,
        error_message,
    } = decision
    else {
        return false;
    };
    core.shared.with(|state| state.retry_attempt = attempt);
    core.publish(
        crate::core::agent_session::events::AgentSessionEvent::AutoRetryStart {
            attempt,
            max_attempts,
            delay_ms: dpi_ai_core::JsNumber::new(delay_ms),
            error_message,
        },
    );
    core.omit_recovery_attempt(message);

    let sleep = CancelToken::new();
    core.shared
        .with(|state| state.start_retry_sleep(sleep.clone()));
    let waited = crate::sleep::sleep(delay_ms, Some(&sleep)).await;
    core.shared.with(|state| state.end_retry_sleep());
    if waited.is_err() {
        finish_cancelled_retry(core);
        return false;
    }
    true
}

/// `_finishCancelledRetry`: reports a retry that an abort interrupted.
fn finish_cancelled_retry(core: &SessionCore) {
    let attempt = core.shared.with(|state| {
        let attempt = state.retry_attempt;
        state.retry_attempt = 0;
        attempt
    });
    if attempt == 0 {
        return;
    }
    core.publish(
        crate::core::agent_session::events::AgentSessionEvent::AutoRetryEnd {
            success: false,
            attempt,
            final_error: Some(crate::core::agent_session::retry::cancelled_message().to_owned()),
        },
    );
}

/// `_runBeforeSettleBoundary`: dispatches `agent_before_settle` and returns whether to continue.
async fn run_before_settle_boundary(core: &SessionCore) -> bool {
    if !core.deps.extensions.has_handlers("agent_before_settle") {
        return core.agent.has_queued_messages();
    }
    core.shared.with(|state| {
        state.is_before_settle = true;
        state.abort_during_before_settle = false;
    });
    let outcome = core.shared.with(|state| state.last_outcome);
    let event = crate::extensions::ExtensionEvent::AgentBeforeSettle;
    let host = core.extension_host();
    let preview = |drafts: &[crate::core::agent_session::extensions::SessionBoundaryDraft]| {
        core.boundary_preview(drafts, BoundaryKind::BeforeSettle)
    };
    let result = core
        .deps
        .extensions
        .emit_boundary(&event, &host, &preview)
        .await;
    let _ = outcome;
    core.commit_boundary_drafts(&result.entries);
    core.flush_pending_custom_messages();
    let final_preview = core.boundary_preview(&[], BoundaryKind::BeforeSettle);
    let aborted_during = core.shared.with(|state| state.abort_during_before_settle);
    core.shared.with(|state| state.is_before_settle = false);
    if aborted_during {
        return false;
    }
    let should_continue = result.continue_run || core.agent.has_queued_messages();
    if should_continue && !final_preview.can_continue {
        if result.continue_run {
            core.report_invalid_boundary_continuation(BoundaryKind::BeforeSettle);
        }
        return false;
    }
    should_continue
}

/// The `finish_turn` hook: dispatches `turn_end` and lets a handler ask for one more request.
pub(crate) async fn finish_turn(
    core: &SessionCore,
    turn: &dpi_agent::AgentTurnContext,
    _signal: &CancelToken,
) -> Option<TurnDecision> {
    let message = &turn.message;
    core.shared.with(|state| {
        state.last_outcome =
            crate::core::agent_session::extensions::activity_outcome(message.stop_reason);
    });
    core.dispatch_turn_end_boundary(turn).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_level_round_trips_through_the_turn_update() {
        for level in crate::defaults::THINKING_LEVEL_OPTIONS {
            assert_eq!(model_thinking_level(level_update(level).to_option()), level);
        }
    }
}
