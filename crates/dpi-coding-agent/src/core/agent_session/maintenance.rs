// Running a compaction, and the boundary drafts a handler's reply turns into entries.
//
// `_runAutoCompaction` and `compact()` in the original are two paths to the same work. They are one
// function here, distinguished by a reason, because the differences are three small ones and keeping them
// apart duplicated forty lines:
//
//   * **Cancellation owner.** A manual compaction holds `_compactionAbortController`; an automatic one
//     holds `_autoCompactionAbortController`. Both are live in [`Maintenance`], and a manual compaction
//     *refuses a prompt* while an automatic one does not.
//   * **Retry continuation.** Only the overflow case asks the loop to continue; a threshold or manual
//     compaction never does.
//   * **Nothing to compact.** A manual entry point reports it as an error ("already compacted", "session
//     too small"); an automatic one returns quietly, because it was a guess about the threshold.
//
// ## The extension's veto and its own compaction
//
// `session_before_compact` may cancel (an extension saying "not now") or supply the summary itself (an
// extension with a smarter summarizer). A supplied compaction skips the model call entirely and is recorded
// as `fromHook: true`, which is what tells a later reader the summary was not dpi's.
//
// ## Recovery omission
//
// `_omitRecoveryAttempt` writes a `context_edit` per entry to omit: the failed assistant message and the
// tool results answering its calls. Both, always - an unpaired tool result fails the *next* request, which
// is a worse failure than the one being recovered from. The edit is a transcript entry rather than a
// rewrite so a resume replays the same omission.

use std::sync::Arc;

use dpi_agent::CancelToken;
use dpi_ai_core::AssistantMessage;

use crate::core::agent_session::SessionError;
use crate::core::agent_session::agent_session::SessionCore;
use crate::core::agent_session::compaction::{estimate_projected, omission_targets};
use crate::core::agent_session::config::CompactionReason;
use crate::core::agent_session::events::{
    AgentSessionEvent, CompactionResult, SummarizationSource,
};
use crate::core::agent_session::extensions::{BeforeCompactResult, SessionBoundaryDraft};
use crate::core::agent_session::seams::{
    CompactionFailure, CompactionPreparation, CompactionSummary, SessionProjection,
};

impl SessionCore {
    /// Whether the projection exceeds the threshold of `model`, `_exceedsCompactionThreshold`.
    #[must_use]
    pub(crate) fn exceeds_compaction_threshold(
        &self,
        model: &dpi_ai_core::Model,
        projection: &SessionProjection,
    ) -> bool {
        let window = model.context_window.get();
        if window <= 0.0 {
            return false;
        }
        let tokens = estimate_projected(
            &projection
                .entries
                .iter()
                .map(
                    |entry| crate::core::agent_session::seams::SessionEntry::Other {
                        id: entry.source_entry_id.clone(),
                        kind: "projected".to_owned(),
                    },
                )
                .collect::<Vec<_>>(),
            &self.deps.store.branch(),
        )
        .tokens;
        crate::core::agent_session::compaction::should_compact(
            tokens,
            window,
            self.deps.settings.compaction_settings(Some(model)),
        )
    }

    /// The same question against the current model.
    #[must_use]
    pub(crate) fn exceeds_compaction_threshold_some(&self, projection: &SessionProjection) -> bool {
        match self.model() {
            Some(model) => self.exceeds_compaction_threshold(&model, projection),
            None => false,
        }
    }

    /// Runs one compaction, `_runAutoCompaction` and the body of `compact()`.
    ///
    /// Returns whether the caller should continue the turn, which is true only for an overflow compaction
    /// that asked to retry.
    pub(crate) async fn run_auto_compaction(
        &self,
        reason: CompactionReason,
        will_retry: bool,
        signal: &CancelToken,
    ) -> bool {
        let Some(model) = self.model() else {
            return false;
        };
        let settings = self.deps.settings.compaction_settings(Some(&model));
        let Some(preparation) = self.deps.compactor.prepare(settings) else {
            if reason == CompactionReason::Manual {
                // The manual entry point reports why; the automatic one was a guess.
                return false;
            }
            return false;
        };

        let token = CancelToken::new();
        self.shared.with(|state| match reason {
            CompactionReason::Manual => state.maintenance.manual = Some(token.clone()),
            _ => state.maintenance.automatic = Some(token.clone()),
        });
        self.publish(AgentSessionEvent::CompactionStart { reason });

        let outcome = self
            .summarize_with_extension(&preparation, reason, None, will_retry, &token, signal)
            .await;

        let result = match outcome {
            Ok(Some(summary)) => summary,
            Ok(None) => {
                self.clear_compaction(reason);
                return false;
            }
            Err(failure) => {
                let aborted = failure.aborted || token.is_cancelled();
                let message = if aborted {
                    None
                } else {
                    Some(match reason {
                        CompactionReason::Overflow => {
                            format!("Context overflow recovery failed: {}", failure.message)
                        }
                        CompactionReason::Threshold => {
                            format!("Auto-compaction failed: {}", failure.message)
                        }
                        CompactionReason::Manual => {
                            format!("Compaction failed: {}", failure.message)
                        }
                    })
                };
                self.clear_compaction(reason);
                self.publish(AgentSessionEvent::CompactionEnd {
                    reason,
                    result: None,
                    aborted,
                    will_retry: false,
                    error_message: message.clone(),
                });
                self.emit_compaction_failed(reason, message.as_deref(), aborted)
                    .await;
                return false;
            }
        };

        // The summary is recorded, then the extension is told about the entry it produced. A
        // cancellation racing the append leaves the entry in place: a summary without its event is
        // recoverable, an event without its summary is not.
        let entry_id = self.deps.store.append_compaction(
            &result.summary,
            &preparation.first_kept_entry_id,
            preparation.tokens_before,
            result.details.clone(),
            result.from_extension,
            result.usage.clone(),
        );
        self.refresh_finalized_context();
        self.publish(AgentSessionEvent::EntryAppended { entry_id });
        let estimated = estimate_projected(&self.projected_entries(), &self.deps.store.branch());
        let reported = CompactionResult {
            summary: result.summary.clone(),
            first_kept_entry_id: preparation.first_kept_entry_id.clone(),
            tokens_before: preparation.tokens_before,
            estimated_tokens_after: estimated.tokens,
            usage: result.usage.clone(),
            details: result.details.clone(),
        };
        self.dispatch_extension(crate::extensions::ExtensionEvent::SessionCompact {
            summary: result.summary,
            tokens_before: dpi_ai_core::JsNumber::new(preparation.tokens_before),
        })
        .await;
        self.clear_compaction(reason);
        self.publish(AgentSessionEvent::CompactionEnd {
            reason,
            result: Some(reported),
            aborted: false,
            will_retry,
            error_message: None,
        });
        if will_retry {
            return true;
        }
        self.agent.has_queued_messages()
    }

    /// Asks the extension, then the compactor, or uses what the extension supplied.
    async fn summarize_with_extension(
        &self,
        preparation: &CompactionPreparation,
        reason: CompactionReason,
        custom_instructions: Option<&str>,
        will_retry: bool,
        token: &CancelToken,
        outer: &CancelToken,
    ) -> Result<Option<SummaryOutcome>, CompactionFailure> {
        let mut result = BeforeCompactResult::default();
        if self.deps.extensions.has_handlers("session_before_compact") {
            let host = self.extension_host();
            result = self
                .deps
                .extensions
                .emit_before_compact(
                    preparation,
                    &self.deps.store.branch(),
                    custom_instructions,
                    reason.as_str(),
                    will_retry,
                    &host,
                )
                .await;
        }
        if result.cancel {
            return Err(CompactionFailure::aborted());
        }
        if let Some(supplied) = result.compaction {
            return Ok(Some(SummaryOutcome {
                summary: supplied.summary,
                usage: supplied.usage,
                details: supplied.details,
                from_extension: true,
            }));
        }

        let settings = self
            .deps
            .settings
            .compaction_settings(self.model().as_ref());
        let Some(selected) = self.model() else {
            return Err(CompactionFailure::new("No model selected"));
        };
        let auth = self.summarization_auth(&selected, outer).await;
        let callbacks = SummarizationRetryCallbacks::new(
            Arc::clone(&self.listeners),
            SummarizationSource::Compaction(reason),
        );
        let summary: CompactionSummary = self
            .deps
            .compactor
            .summarize(
                preparation,
                &auth,
                custom_instructions,
                Some(&callbacks),
                token,
            )
            .await
            .map_err(|failure| {
                if failure.aborted || token.is_cancelled() {
                    CompactionFailure::aborted()
                } else {
                    failure
                }
            })?;
        let _ = settings;
        Ok(Some(SummaryOutcome {
            summary: summary.summary,
            usage: summary.usage,
            details: summary.details,
            from_extension: false,
        }))
    }

    /// Clears the compaction handle for `reason`, which is what makes the session idle again.
    pub(crate) fn clear_compaction(&self, reason: CompactionReason) {
        self.shared.with(|state| match reason {
            CompactionReason::Manual => state.maintenance.manual = None,
            _ => state.maintenance.automatic = None,
        });
        self.resolve_idle_wait();
    }

    /// Reports a compaction failure to extensions, `_emitSessionCompactFailed`.
    pub(crate) async fn emit_compaction_failed(
        &self,
        reason: CompactionReason,
        error_message: Option<&str>,
        aborted: bool,
    ) {
        if !self.deps.extensions.has_handlers("session_compact_failed") {
            return;
        }
        self.dispatch_extension(crate::extensions::ExtensionEvent::SessionCompactFailed {
            message: match (error_message, aborted) {
                (Some(message), _) => message.to_owned(),
                (None, true) => format!("{} compaction cancelled", reason.as_str()),
                (None, false) => format!("{} compaction failed", reason.as_str()),
            },
        })
        .await;
    }

    /// Persistently omits a failed attempt and its tool results, `_omitRecoveryAttempt`.
    pub(crate) fn omit_recovery_attempt(&self, message: &AssistantMessage) {
        let messages = self.agent.messages();
        let entry_ids = self.entry_ids();
        let message_entry_id = self.find_persisted_entry_id(message);
        let targets = omission_targets(message, message_entry_id.as_deref(), &messages, &entry_ids);
        if targets.is_empty() {
            return;
        }
        for target in targets {
            let edit_id = self.deps.store.append_context_edit(&target, None);
            self.publish(AgentSessionEvent::EntryAppended { entry_id: edit_id });
        }
        self.refresh_finalized_context();
    }

    /// The manual compaction entry point, `/compact` and `ctx.compact()`.
    ///
    /// # Errors
    ///
    /// [`SessionError::NothingToCompact`] when there is nothing, [`SessionError::NoModelSelected`] without a
    /// model, and [`SessionError::CompactionFailed`] when the summarization call failed.
    pub async fn compact(
        &self,
        custom_instructions: Option<&str>,
    ) -> Result<CompactionResult, SessionError> {
        self.abort().await;
        // The original publishes `compaction_start` before it checks whether there is anything to
        // compact, so a refusal still ends with a `compaction_end` carrying the message - which is
        // the error a user reads from `/compact` on a session that is too small.
        self.publish(AgentSessionEvent::CompactionStart {
            reason: CompactionReason::Manual,
        });
        let model = match self.model() {
            Some(model) => model,
            None => {
                let message = SessionError::NoModelSelected.to_string();
                self.publish(AgentSessionEvent::CompactionEnd {
                    reason: CompactionReason::Manual,
                    result: None,
                    aborted: false,
                    will_retry: false,
                    error_message: Some(format!("Compaction failed: {message}")),
                });
                return Err(SessionError::NoModelSelected);
            }
        };
        let settings = self.deps.settings.compaction_settings(Some(&model));
        let branch = self.deps.store.branch();
        let Some(preparation) = self.deps.compactor.prepare(settings) else {
            let reason = if branch.last().is_some_and(|entry| {
                matches!(
                    entry,
                    crate::core::agent_session::seams::SessionEntry::Compaction { .. }
                )
            }) {
                "Already compacted"
            } else {
                "Nothing to compact (session too small)"
            };
            self.publish(AgentSessionEvent::CompactionEnd {
                reason: CompactionReason::Manual,
                result: None,
                aborted: false,
                will_retry: false,
                error_message: Some(format!("Compaction failed: {reason}")),
            });
            return Err(SessionError::NothingToCompact {
                reason: reason.to_owned(),
            });
        };

        let token = CancelToken::new();
        self.shared
            .with(|state| state.maintenance.manual = Some(token.clone()));
        let outcome = self
            .summarize_with_extension(
                &preparation,
                CompactionReason::Manual,
                custom_instructions,
                false,
                &token,
                &token,
            )
            .await;
        let outcome = match outcome {
            Ok(Some(outcome)) => outcome,
            Ok(None) => {
                self.clear_compaction(CompactionReason::Manual);
                return Err(SessionError::CompactionFailed {
                    message: "Compaction produced no summary".to_owned(),
                });
            }
            Err(failure) => {
                let aborted = failure.aborted || token.is_cancelled();
                self.clear_compaction(CompactionReason::Manual);
                let error_message = if aborted {
                    None
                } else {
                    Some(format!("Compaction failed: {}", failure.message))
                };
                self.publish(AgentSessionEvent::CompactionEnd {
                    reason: CompactionReason::Manual,
                    result: None,
                    aborted,
                    will_retry: false,
                    error_message: error_message.clone(),
                });
                self.emit_compaction_failed(
                    CompactionReason::Manual,
                    error_message.as_deref(),
                    aborted,
                )
                .await;
                return Err(SessionError::CompactionFailed {
                    message: failure.message,
                });
            }
        };

        let entry_id = self.deps.store.append_compaction(
            &outcome.summary,
            &preparation.first_kept_entry_id,
            preparation.tokens_before,
            outcome.details.clone(),
            outcome.from_extension,
            outcome.usage.clone(),
        );
        self.refresh_finalized_context();
        self.publish(AgentSessionEvent::EntryAppended { entry_id });
        let estimated = estimate_projected(&self.projected_entries(), &self.deps.store.branch());
        let reported = CompactionResult {
            summary: outcome.summary.clone(),
            first_kept_entry_id: preparation.first_kept_entry_id.clone(),
            tokens_before: preparation.tokens_before,
            estimated_tokens_after: estimated.tokens,
            usage: outcome.usage,
            details: outcome.details,
        };
        self.dispatch_extension(crate::extensions::ExtensionEvent::SessionCompact {
            summary: outcome.summary,
            tokens_before: dpi_ai_core::JsNumber::new(preparation.tokens_before),
        })
        .await;
        self.clear_compaction(CompactionReason::Manual);
        self.publish(AgentSessionEvent::CompactionEnd {
            reason: CompactionReason::Manual,
            result: Some(reported.clone()),
            aborted: false,
            will_retry: false,
            error_message: None,
        });
        Ok(reported)
    }

    /// Applies boundary drafts to the store and publishes each appended entry, `_commitBoundaryDrafts`.
    pub(crate) fn commit_boundary_drafts(&self, drafts: &[SessionBoundaryDraft]) {
        if drafts.is_empty() {
            return;
        }
        for draft in drafts {
            let id = crate::core::agent_session::checkpoints::apply_draft(
                self.deps.store.as_ref(),
                draft,
            );
            self.publish(AgentSessionEvent::EntryAppended { entry_id: id });
        }
        self.refresh_finalized_context();
    }

    /// Reports a boundary that asked to continue without a runnable context.
    pub(crate) fn report_invalid_boundary_continuation(
        &self,
        boundary: crate::core::agent_session::checkpoints::BoundaryKind,
    ) {
        self.deps
            .extensions
            .report_error(crate::extensions::ExtensionError::new(
                "<boundary>",
                boundary.as_str(),
                format!(
                    "{} requested continuation without runnable model context",
                    boundary.as_str()
                ),
            ));
    }

    /// The projection expressed as entries, which is what the estimates take.
    pub(crate) fn projected_entries(&self) -> Vec<crate::core::agent_session::seams::SessionEntry> {
        self.deps
            .store
            .projection()
            .entries
            .iter()
            .map(
                |entry| crate::core::agent_session::seams::SessionEntry::Other {
                    id: entry.source_entry_id.clone(),
                    kind: "projected".to_owned(),
                },
            )
            .collect()
    }
}

/// What the summarization step produced, before it becomes an entry.
#[derive(Clone, Debug)]
struct SummaryOutcome {
    summary: String,
    usage: Option<dpi_ai_core::Usage>,
    details: Option<dpi_ai_core::JsonValue>,
    from_extension: bool,
}

/// The retry observer a summarization call reports through, `_summarizationRetryCallbacks`.
///
/// The three events are the original's, unchanged: a retry that is scheduled, one that starts, and the
/// end of the retrying. `source` rides on the second because a renderer rebuilds its indicator from
/// it - a compaction's retry and a branch summary's look the same but follow different operations.
pub(crate) struct SummarizationRetryCallbacks {
    listeners: Arc<crate::core::agent_session::agent_session::Listeners>,
    source: SummarizationSource,
}

impl SummarizationRetryCallbacks {
    /// An observer that publishes through `listeners`.
    pub(crate) fn new(
        listeners: Arc<crate::core::agent_session::agent_session::Listeners>,
        source: SummarizationSource,
    ) -> Self {
        Self { listeners, source }
    }

    /// Publishes one event to the session's listeners.
    fn publish(&self, event: AgentSessionEvent) {
        crate::core::agent_session::agent_session::deliver(&self.listeners, &event);
    }
}

#[async_trait::async_trait]
impl dpi_ai::RetryCallbacks for SummarizationRetryCallbacks {
    async fn on_retry_scheduled(
        &self,
        attempt: u32,
        max_attempts: f64,
        delay_ms: f64,
        error_message: &str,
    ) {
        self.publish(AgentSessionEvent::SummarizationRetryScheduled {
            attempt,
            max_attempts: max_attempts as u32,
            delay_ms: dpi_ai_core::JsNumber::new(delay_ms),
            error_message: error_message.to_owned(),
        });
    }

    async fn on_retry_attempt_start(&self) {
        self.publish(AgentSessionEvent::SummarizationRetryAttemptStart {
            source: self.source,
        });
    }

    async fn on_retry_finished(&self, _success: bool, _attempt: u32, _final_error: Option<&str>) {
        self.publish(AgentSessionEvent::SummarizationRetryFinished);
    }
}

/// The level a compaction's summary request runs at, for a caller assembling one by hand.
#[must_use]
pub fn summary_level(core: &SessionCore) -> dpi_ai_core::ModelThinkingLevel {
    core.thinking_level()
}
